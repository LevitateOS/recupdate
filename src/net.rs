//! HTTP: the resumed downloads of a release's archives. The request itself is Recipe's `signed`
//! library's.

use anyhow::{anyhow, Context, Result};
use recipe_signed::net::{request, CallError, NetError};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

/// A `Read` adapter that hashes every byte passing through it with SHA-256
/// and tracks total bytes read, optionally bounding reads to `max_bytes`.
pub struct TeeSha256<R> {
    inner: R,
    hasher: Sha256,
    bytes: u64,
    max_bytes: Option<u64>,
}

impl<R: Read> TeeSha256<R> {
    pub fn new(inner: R, max_bytes: Option<u64>) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            bytes: 0,
            max_bytes,
        }
    }

    /// Drain any unread trailing bytes from `inner` and return `(sha256_hex, total_bytes)`.
    pub fn drain_and_finish(mut self) -> std::io::Result<(String, u64)> {
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = self.read(&mut buf)?;
            if n == 0 {
                break;
            }
        }
        Ok((crate::util::hex(&self.hasher.finalize()), self.bytes))
    }
}

impl<R: Read> Read for TeeSha256<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.bytes = self.bytes.saturating_add(n as u64);
            if let Some(limit) = self.max_bytes {
                if self.bytes > limit {
                    return Err(std::io::Error::other(format!(
                        "stream exceeded the {limit} byte limit"
                    )));
                }
            }
            self.hasher.update(&buf[..n]);
        }
        Ok(n)
    }
}

/// SHA-256 of a file, as lowercase hex.
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(crate::util::hex(&hasher.finalize()))
}

/// The seconds to wait before each further try of a download that was cut.
const PAUSES: [u64; 4] = [1, 2, 4, 8];

/// Why one try of a download did not finish.
enum Fail {
    /// The connection or the server: what has arrived is kept, and another try goes on from there.
    Cut(anyhow::Error),
    /// Another try would not help.
    Final(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for Fail {
    fn from(error: E) -> Self {
        Fail::Final(error.into())
    }
}

/// Download bytes `0..size` of `url` to `part`. When `request_exact_range` is true, sends an
/// explicit `Range: bytes=<have>-<size-1>` header so a prefix download stops early without
/// fetching the tail of a larger remote file.
pub fn download_bounded(
    url: &str,
    part: &Path,
    size: u64,
    request_exact_range: bool,
    progress: &mut dyn FnMut(u64),
) -> Result<String> {
    let length = || fs::metadata(part).map(|m| m.len()).unwrap_or(0);
    let mut hashed = (0, Sha256::new());
    let mut counted_at = length();
    let mut tries = 0;
    loop {
        crate::stop::check()?;
        let error = match attempt(
            url,
            part,
            size,
            request_exact_range,
            &mut hashed,
            progress,
        ) {
            Ok(sha256) => return Ok(sha256),
            Err(Fail::Final(error)) => return Err(error),
            Err(Fail::Cut(error)) => error,
        };
        crate::stop::check()?;
        let have = length();
        if have > counted_at.saturating_add(size / 20) {
            counted_at = have;
            tries = 0;
        }
        let Some(pause) = PAUSES.get(tries) else {
            return Err(error.context(
                "the download did not finish; what has arrived is kept, and the next run goes on from there",
            ));
        };
        tries += 1;
        eprintln!("recupdate: {error:#}; going on in {pause} s");
        std::thread::sleep(Duration::from_secs(*pause));
    }
}

/// One try of [`download_bounded`]. `hashed` is how much of `part` the tries before it have hashed.
fn attempt(
    url: &str,
    part: &Path,
    size: u64,
    request_exact_range: bool,
    hashed: &mut (u64, Sha256),
    progress: &mut dyn FnMut(u64),
) -> std::result::Result<String, Fail> {
    let mut have = fs::metadata(part).map(|m| m.len()).unwrap_or(0);
    if have > size {
        fs::remove_file(part)?;
        have = 0;
    }
    if have == size {
        progress(size);
        return if size == 0 {
            // The caller renames this file into place: leave the empty
            // file the early return used to skip creating.
            fs::File::create(part)?;
            Ok(crate::util::hex(&Sha256::new().finalize()))
        } else {
            Ok(sha256_file(part)?)
        };
    }
    let range_header = if request_exact_range && size > 0 {
        Some(format!("bytes={have}-{}", size - 1))
    } else if have > 0 {
        Some(format!("bytes={have}-"))
    } else {
        None
    };
    let response = match request(url, range_header.as_deref()) {
        Ok(r) => r,
        Err(CallError::Status(416, _)) if have > 0 => {
            // The partial file does not fit what the server has; start over.
            fs::remove_file(part)?;
            return attempt(url, part, size, request_exact_range, hashed, progress);
        }
        // Refused: asking again gets the same answer, unless the server only has no time now.
        Err(CallError::Status(code, req_url)) if code < 500 && code != 429 => {
            return Err(Fail::Final(anyhow::Error::new(NetError::Status {
                url: req_url,
                code,
            })));
        }
        Err(CallError::Status(code, req_url)) => {
            return Err(Fail::Cut(anyhow::Error::new(NetError::Status {
                url: req_url,
                code,
            })));
        }
        Err(CallError::Refused(err)) => return Err(Fail::Final(err)),
        Err(CallError::Transport(err)) => return Err(Fail::Cut(err)),
    };
    let resumed = response.status() == 206 && have > 0;
    let mut file = if resumed {
        fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(part)?
    } else {
        have = 0;
        fs::File::create(part)?
    };
    // Hash the resumed prefix from disk, then the arriving bytes, so the
    // caller gets the whole-file digest without re-reading the file.
    if !resumed || hashed.0 != have {
        *hashed = (0, Sha256::new());
        if resumed {
            let mut existing = fs::File::open(part)?;
            hashed.0 = std::io::copy(&mut existing, &mut hashed.1)?;
        }
    }
    let take_limit = if request_exact_range {
        size.checked_sub(have)
            .ok_or_else(|| Fail::Final(anyhow!("invalid download size {size}")))?
    } else {
        size.checked_sub(have)
            .and_then(|d| d.checked_add(1))
            .ok_or_else(|| Fail::Final(anyhow!("invalid download size {size}")))?
    };
    let mut reader = response.into_reader().take(take_limit);
    let mut done = have;
    let mut buf = vec![0u8; 256 * 1024];
    let mut last = Instant::now();
    loop {
        if let Err(err) = crate::stop::check() {
            let _ = file.flush();
            return Err(Fail::Final(err));
        }
        let n = reader
            .read(&mut buf)
            .with_context(|| format!("reading {url}"))
            .map_err(Fail::Cut)?;
        if n == 0 {
            break;
        }
        done += n as u64;
        if done > size {
            drop(file);
            let _ = fs::remove_file(part);
            return Err(Fail::Final(anyhow!(
                "{url} sent more than the {size} bytes the manifest names"
            )));
        }
        file.write_all(&buf[..n])?;
        hashed.1.update(&buf[..n]);
        hashed.0 = done;
        if request_exact_range && done == size {
            break;
        }
        if last.elapsed() >= Duration::from_millis(250) {
            progress(done);
            last = Instant::now();
        }
    }
    file.flush()?;
    progress(done);
    if done != size {
        return Err(Fail::Cut(anyhow!(
            "{url} ended after {done} of {size} bytes"
        )));
    }
    Ok(crate::util::hex(&std::mem::take(&mut hashed.1).finalize()))
}
