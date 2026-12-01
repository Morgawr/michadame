use anyhow::{ensure, Context, Result};
use arboard::SetExtLinux;
use std::{
    fs::File,
    io::{self, Seek, SeekFrom, Write},
    os::fd::AsRawFd,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
};

const MAX_CLIP_BYTES: usize = 256 * 1024 * 1024;

#[derive(Default)]
pub struct Clipboard {
    bytes: Arc<AtomicUsize>,
    state: Mutex<State>,
}
#[derive(Default)]
struct State {
    closed: bool,
    directory: Option<tempfile::TempDir>,
    current: Option<Published>,
}
struct Published {
    file: tempfile::NamedTempFile,
    reservation: Reservation,
    // X11 serves the selection while this connection remains alive.
    backend: Option<arboard::Clipboard>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReserveRequest {
    pub limit: usize,
    pub budget: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileTemplate {
    pub prefix: String,
    pub suffix: String,
}

pub struct Reservation {
    owner: Arc<AtomicUsize>,
    pub limit: usize,
}
impl Drop for Reservation {
    fn drop(&mut self) {
        self.owner.fetch_sub(self.limit, Ordering::AcqRel);
    }
}

impl Clipboard {
    pub fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Acquire)
    }

    pub fn reserve(self: &Arc<Self>, request: ReserveRequest) -> Result<Reservation> {
        ensure!(
            request.limit <= MAX_CLIP_BYTES,
            "Clipboard clip exceeds 256 MiB; lower the replay bitrate"
        );
        self.bytes.try_update(Ordering::AcqRel, Ordering::Acquire, |old| {
            old.checked_add(request.limit)
                .filter(|total| *total <= request.budget)
        }).map_err(|_| anyhow::anyhow!("Not enough replay RAM for the clipboard clip; increase the RAM budget or lower the bitrate"))?;
        Ok(Reservation {
            owner: self.bytes.clone(),
            limit: request.limit,
        })
    }

    pub fn file_with_prefix(&self, template: &FileTemplate) -> Result<tempfile::NamedTempFile> {
        let mut state = self.state.lock().unwrap();
        ensure!(!state.closed, "Clipboard export cancelled during shutdown");
        // Never fall back to a disk-backed TMPDIR or the recording directory.
        require_ram_filesystem(&File::open("/tmp")?)?;
        if state.directory.is_none() {
            state.directory = Some(
                tempfile::Builder::new()
                    .prefix("michadame-clipboard-")
                    .tempdir_in("/tmp")?,
            );
        }
        let file = tempfile::Builder::new()
            .prefix(&template.prefix)
            .suffix(&template.suffix)
            .tempfile_in(state.directory.as_ref().unwrap().path())?;
        require_ram_filesystem(file.as_file())?;
        Ok(file)
    }

    pub fn file(&self, suffix: &str) -> Result<tempfile::NamedTempFile> {
        self.file_with_prefix(&FileTemplate {
            prefix: "replay-".into(),
            suffix: suffix.into(),
        })
    }

    pub fn publish(
        &self,
        file: tempfile::NamedTempFile,
        reservation: Reservation,
    ) -> Result<usize> {
        self.publish_with(file, reservation, |path| {
            // All display-server interaction runs on the export worker.
            let mut backend =
                arboard::Clipboard::new().context("Cannot connect to the Linux clipboard")?;
            backend
                .set()
                .exclude_from_history()
                .file_list(&[path])
                .context("Cannot offer the file to the Linux clipboard")?;
            Ok(Some(backend))
        })
    }

    pub fn publish_bytes(self: &Arc<Self>, template: &FileTemplate, bytes: &[u8]) -> Result<usize> {
        self.publish_bytes_with(template, bytes, |path| {
            let mut backend =
                arboard::Clipboard::new().context("Cannot connect to the Linux clipboard")?;
            backend
                .set()
                .exclude_from_history()
                .file_list(&[path])
                .context("Cannot offer the file to the Linux clipboard")?;
            Ok(Some(backend))
        })
    }

    pub fn publish_bytes_with(
        self: &Arc<Self>,
        template: &FileTemplate,
        bytes: &[u8],
        offer: impl FnOnce(&std::path::Path) -> Result<Option<arboard::Clipboard>>,
    ) -> Result<usize> {
        let reservation = self.reserve(ReserveRequest {
            limit: bytes.len(),
            budget: usize::MAX,
        })?;
        let mut file = self.file_with_prefix(template)?;
        file.write_all(bytes)?;
        file.flush()?;
        self.publish_with(file, reservation, offer)
    }

    fn publish_with(
        &self,
        file: tempfile::NamedTempFile,
        mut reservation: Reservation,
        offer: impl FnOnce(&std::path::Path) -> Result<Option<arboard::Clipboard>>,
    ) -> Result<usize> {
        let size = file.as_file().metadata()?.len() as usize;
        ensure!(
            size > 0 && size <= reservation.limit,
            "Invalid clipboard clip size"
        );
        ensure!(
            !self.state.lock().unwrap().closed,
            "Clipboard export cancelled during shutdown"
        );
        let backend = offer(file.path())?;
        let mut state = self.state.lock().unwrap();
        ensure!(!state.closed, "Clipboard export cancelled during shutdown");
        self.bytes
            .fetch_sub(reservation.limit - size, Ordering::AcqRel);
        reservation.limit = size;
        let old = state.current.replace(Published {
            file,
            reservation,
            backend,
        });
        drop(state);
        // Keep the last clip even if a clipboard manager takes selection ownership.
        // It is removed only when another replay replaces it or on application exit.
        drop(old);
        Ok(size)
    }

    pub fn close(&self) {
        let (current, directory) = {
            let mut state = self.state.lock().unwrap();
            state.closed = true;
            (state.current.take(), state.directory.take())
        };
        if let Some(Published {
            file,
            reservation,
            backend,
        }) = current
        {
            drop(file);
            drop(reservation);
            // A display server may be slow: never join its event thread on the UI.
            let _ = std::thread::Builder::new()
                .name("clipboard-cleanup".into())
                .spawn(move || drop(backend));
        }
        // Also unlinks an in-flight export; its open fd cannot leave a named file behind.
        drop(directory);
    }
}

fn require_ram_filesystem(file: &File) -> Result<()> {
    let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
    let result = unsafe { libc::fstatfs(file.as_raw_fd(), fs.as_mut_ptr()) };
    ensure!(
        result == 0,
        "Cannot inspect temporary filesystem: {}",
        io::Error::last_os_error()
    );
    let kind = unsafe { fs.assume_init() }.f_type;
    ensure!(
        kind == libc::TMPFS_MAGIC,
        "Clipboard export requires RAM-backed /tmp; no file was written to disk"
    );
    Ok(())
}

/// Enforce the reserved byte limit while muxing, including seeks to write MP4 tables.
pub struct LimitedFile {
    file: File,
    limit: u64,
    position: u64,
}
impl LimitedFile {
    pub fn new(file: File, limit: usize) -> Self {
        Self {
            file,
            limit: limit as u64,
            position: 0,
        }
    }
}
impl Write for LimitedFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() as u64 > self.limit.saturating_sub(self.position) {
            return Err(io::Error::other(
                "Clipboard clip exceeded its RAM reservation",
            ));
        }
        let written = self.file.write(buf)?;
        self.position += written as u64;
        Ok(written)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}
impl Seek for LimitedFile {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let next = match from {
            SeekFrom::Start(at) => i128::from(at),
            SeekFrom::Current(offset) => i128::from(self.position) + i128::from(offset),
            SeekFrom::End(offset) => i128::from(self.file.metadata()?.len()) + i128::from(offset),
        };
        if !(0..=i128::from(self.limit)).contains(&next) {
            return Err(io::Error::other(
                "Clipboard seek exceeds its RAM reservation",
            ));
        }
        self.position = self.file.seek(SeekFrom::Start(next as u64))?;
        Ok(self.position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservations_release_on_failure_and_enforce_combined_budget() {
        let clipboard = Arc::new(Clipboard::default());
        let first = clipboard
            .reserve(ReserveRequest {
                limit: 100,
                budget: 200,
            })
            .unwrap();
        assert!(clipboard
            .reserve(ReserveRequest {
                limit: 101,
                budget: 200
            })
            .is_err());
        assert!(clipboard
            .reserve(ReserveRequest {
                limit: MAX_CLIP_BYTES + 1,
                budget: usize::MAX,
            })
            .is_err());
        let second = clipboard
            .reserve(ReserveRequest {
                limit: 100,
                budget: 200,
            })
            .unwrap();
        assert_eq!(clipboard.bytes(), 200);
        drop(first);
        drop(second);
        assert_eq!(clipboard.bytes(), 0);
    }

    #[test]
    fn failed_copy_preserves_previous_file_and_replacement_releases_it() {
        if require_ram_filesystem(&File::open("/tmp").unwrap()).is_err() {
            return;
        }
        let clipboard = Arc::new(Clipboard::default());
        let mut first = clipboard.file(".mp4").unwrap();
        first.write_all(b"clip").unwrap();
        let original = first.path().to_owned();
        clipboard
            .publish_with(
                first,
                clipboard
                    .reserve(ReserveRequest {
                        limit: 8,
                        budget: 12,
                    })
                    .unwrap(),
                |_| Ok(None),
            )
            .unwrap();
        assert_eq!(clipboard.bytes(), 4);
        let mut failed = clipboard.file(".mp4").unwrap();
        failed.write_all(b"fail").unwrap();
        let failed_path = failed.path().to_owned();
        assert!(clipboard
            .publish_with(
                failed,
                clipboard
                    .reserve(ReserveRequest {
                        limit: 8,
                        budget: 12,
                    })
                    .unwrap(),
                |_| anyhow::bail!("no clipboard")
            )
            .is_err());
        assert!(original.exists());
        assert!(!failed_path.exists());
        assert_eq!(clipboard.bytes(), 4);
        let mut second = clipboard.file(".mp4").unwrap();
        second.write_all(b"clip2").unwrap();
        let replacement = second.path().to_owned();
        clipboard
            .publish_with(
                second,
                clipboard
                    .reserve(ReserveRequest {
                        limit: 8,
                        budget: 12,
                    })
                    .unwrap(),
                |_| Ok(None),
            )
            .unwrap();
        assert!(!original.exists());
        assert!(replacement.exists());
        assert_eq!(clipboard.bytes(), 5);
        let mut racing = clipboard.file(".mp4").unwrap();
        racing.write_all(b"late").unwrap();
        assert!(clipboard
            .publish_with(
                racing,
                clipboard
                    .reserve(ReserveRequest {
                        limit: 7,
                        budget: 12,
                    })
                    .unwrap(),
                |_| {
                    clipboard.close();
                    Ok(None)
                }
            )
            .is_err());
        assert!(!replacement.exists());
        assert_eq!(clipboard.bytes(), 0);
    }

    #[test]
    fn ram_files_are_private_bounded_and_removed_on_shutdown() {
        use std::os::unix::fs::PermissionsExt;
        let clipboard = Clipboard::default();
        // memfd always supplies a RAM-backed test fd, even on hosts with disk /tmp.
        let fd = unsafe { libc::memfd_create(c"replay-test".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        use std::os::fd::FromRawFd;
        let file = unsafe { File::from_raw_fd(fd) };
        require_ram_filesystem(&file).unwrap();
        let mut limited = LimitedFile::new(file, 4);
        limited.write_all(b"1234").unwrap();
        assert!(limited.write_all(b"5").is_err());
        limited.seek(SeekFrom::Start(0)).unwrap();
        limited.write_all(b"abcd").unwrap();
        assert!(limited.seek(SeekFrom::Start(5)).is_err());
        assert_eq!(limited.file.metadata().unwrap().len(), 4);
        if require_ram_filesystem(&File::open("/tmp").unwrap()).is_err() {
            assert!(clipboard.file(".mp4").is_err());
            return;
        }
        let pending = clipboard.file(".mp4").unwrap();
        let path = pending.path().to_owned();
        assert_eq!(
            pending.as_file().metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        clipboard.close();
        assert!(!path.exists());
        assert!(clipboard.file(".mp4").is_err());
    }

    #[test]
    fn publish_bytes_creates_ram_file_and_replaces_previous() {
        if require_ram_filesystem(&File::open("/tmp").unwrap()).is_err() {
            return;
        }
        let clipboard = Arc::new(Clipboard::default());
        let template = FileTemplate {
            prefix: "screenshot-".into(),
            suffix: ".jpg".into(),
        };
        let size1 = clipboard
            .publish_bytes_with(&template, b"first-image-data", |_| Ok(None))
            .unwrap();
        assert_eq!(size1, 16);
        assert_eq!(clipboard.bytes(), 16);

        let size2 = clipboard
            .publish_bytes_with(&template, b"second-image-bytes-longer", |_| Ok(None))
            .unwrap();
        assert_eq!(size2, 25);
        assert_eq!(clipboard.bytes(), 25);

        clipboard.close();
        assert_eq!(clipboard.bytes(), 0);
    }
}
