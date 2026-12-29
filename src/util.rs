//! Small helpers: what Recipe's `signed` library has, a bounded reader and the PATH lookup.

use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub use recipe_signed::util::*;

/// A `Read` adapter that caps total bytes read from `inner` and fails with an
/// `io::Error` if the stream exceeds `limit`.
pub struct BoundedReader<R> {
    inner: R,
    read: u64,
    limit: u64,
    label: String,
}

impl<R> BoundedReader<R> {
    pub fn new(inner: R, limit: u64, label: &str) -> Self {
        Self {
            inner,
            read: 0,
            limit,
            label: label.to_owned(),
        }
    }

    pub fn into_inner(self) -> R {
        self.inner
    }
}

impl<R: Read> Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.read = self.read.saturating_add(n as u64);
            if self.read > self.limit {
                return Err(io::Error::other(format!(
                    "decompressed stream {} exceeds {} bytes",
                    self.label, self.limit
                )));
            }
        }
        Ok(n)
    }
}

/// The first executable called `name` on PATH (skipping relative PATH entries).
pub fn which(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")?
        .to_string_lossy()
        .split(':')
        .filter(|dir| dir.starts_with('/'))
        .map(|dir| Path::new(dir).join(name))
        .find(|path| {
            fs::metadata(path)
                .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        })
}
