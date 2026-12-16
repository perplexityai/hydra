//! File access, serialized edits, and shutdown tracking for blocking operations.

use anyhow::{Context, Result, ensure};
use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::sync::RwLock;

#[derive(Debug, Default)]
pub struct FileOperations {
    edits: Arc<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>>,
    active: Arc<RwLock<()>>,
}

impl FileOperations {
    pub(super) async fn edit<T: Send + 'static>(
        &self,
        path: PathBuf,
        operation: impl FnOnce(&Path) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let edits = self.edits.clone();
        self.blocking(move || {
            let path = path.canonicalize().context("resolving edit target")?;
            let lock = edits
                .lock()
                .expect("edit locks poisoned")
                .entry(path.clone())
                .or_default()
                .clone();
            let _guard = lock.lock().expect("edit lock poisoned");
            operation(&path)
        })
        .await
    }

    pub(super) async fn blocking<T: Send + 'static>(
        &self,
        operation: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let guard = self.active.clone().read_owned().await;
        match tokio::task::spawn_blocking(move || {
            let _guard = guard;
            operation()
        })
        .await
        {
            Ok(result) => result,
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) async fn drain(&self) {
        // Started blocking operations outlive peer cancellation. Finalize only after they finish.
        drop(self.active.write().await);
    }
}

pub(super) fn read_regular(path: &Path, limit: usize, writable: bool) -> Result<(File, Vec<u8>)> {
    let mut options = OpenOptions::new();
    options.read(true).write(writable);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let mut file = options.open(path).context("opening file")?;
    ensure!(file.metadata()?.is_file(), "expected a regular file");
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= limit,
        "file exceeds {limit} bytes; resize with a shell command"
    );
    Ok((file, bytes))
}
