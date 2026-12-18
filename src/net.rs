//! HTTP: bounded downloads with ureq (the client Recipe uses).

use anyhow::{bail, ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

fn agent() -> ureq::Agent {
    // One agent for the process: its connection pool is shared, so the
    // small fetches of a check (channel, signature, revocation list)
    // reuse connections instead of a fresh TLS session each.
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT
        .get_or_init(|| {
            ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(30))
                .timeout_read(Duration::from_secs(60))
                .user_agent("recupdate")
                .build()
        })
        .clone()
}

/// A download that did not happen: the server answered an error status, or could not be
/// reached at all. Callers tell "offline" from "the file failed to verify" by this type.
#[derive(Debug)]
pub enum NetError {
    Status { url: String, code: u16 },
    Transport { url: String, text: String },
}

impl std::fmt::Display for NetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NetError::Status { url, code } => write!(f, "{url} answered HTTP status {code}"),
            NetError::Transport { url, text } => write!(f, "cannot reach {url}: {text}"),
        }
    }
}

impl std::error::Error for NetError {}

/// The download failure in `error`'s chain, if the error is one.
pub fn net_error(error: &anyhow::Error) -> Option<&NetError> {
    error.chain().find_map(|e| e.downcast_ref::<NetError>())
}

fn describe(error: ureq::Error, url: &str) -> anyhow::Error {
    match error {
        ureq::Error::Status(code, _) => anyhow::Error::new(NetError::Status {
            url: url.to_owned(),
            code,
        }),
        other => anyhow::Error::new(NetError::Transport {
            url: url.to_owned(),
            text: other.to_string(),
        }),
    }
}

/// Download a small file into memory; refuse more than `limit` bytes.
pub fn get_bounded(url: &str, limit: u64) -> Result<Vec<u8>> {
    let response = agent().get(url).call().map_err(|e| describe(e, url))?;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading {url}"))?;
    ensure!(
        bytes.len() as u64 <= limit,
        "{url} is larger than the {limit} byte limit"
    );
    Ok(bytes)
}

/// Open an HTTP GET response body as a streaming reader.
pub fn open_stream(url: &str) -> Result<Box<dyn Read + Send + Sync>> {
    let response = agent().get(url).call().map_err(|e| describe(e, url))?;
    Ok(response.into_reader())
}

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

/// Download `url` to `part`, resuming with a Range request when `part` exists. The file ends at
/// exactly `size` bytes. `progress(done)` is called as bytes arrive. Returns the SHA-256 of
/// the complete file (the resume prefix hashed from disk, the rest while it arrives), so
/// callers need not read the file back to verify it.
pub fn download(
    url: &str,
    part: &Path,
    size: u64,
    progress: &mut dyn FnMut(u64),
) -> Result<String> {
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
            sha256_file(part)
        };
    }
    let agent = agent();
    let mut request = agent.get(url);
    if have > 0 {
        request = request.set("Range", &format!("bytes={have}-"));
    }
    let response = match request.call() {
        Ok(r) => r,
        Err(ureq::Error::Status(416, _)) if have > 0 => {
            // The partial file does not fit what the server has; start over.
            fs::remove_file(part)?;
            return download(url, part, size, progress);
        }
        Err(e) => return Err(describe(e, url)),
    };
    let resumed = response.status() == 206;
    let mut file = if resumed {
        fs::OpenOptions::new().append(true).create(true).open(part)?
    } else {
        have = 0;
        fs::File::create(part)?
    };
    // Hash the resumed prefix from disk, then the arriving bytes, so the
    // caller gets the whole-file digest without re-reading the file.
    let mut hasher = Sha256::new();
    if resumed && have > 0 {
        let mut existing = fs::File::open(part)?;
        std::io::copy(&mut existing, &mut hasher)?;
    }
    let mut reader = response.into_reader().take(size - have + 1);
    let mut done = have;
    let mut buf = vec![0u8; 256 * 1024];
    let mut last = Instant::now();
    loop {
        let n = reader
            .read(&mut buf)
            .with_context(|| format!("reading {url}"))?;
        if n == 0 {
            break;
        }
        done += n as u64;
        if done > size {
            drop(file);
            let _ = fs::remove_file(part);
            bail!("{url} sent more than the {size} bytes the manifest names");
        }
        file.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
        if last.elapsed() >= Duration::from_millis(250) {
            progress(done);
            last = Instant::now();
        }
    }
    file.flush()?;
    progress(done);
    ensure!(
        done == size,
        "{url} ended after {done} of {size} bytes; run fetch again to resume"
    );
    Ok(crate::util::hex(&hasher.finalize()))
}
