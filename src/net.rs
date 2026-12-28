//! HTTP: bounded downloads with ureq (the client Recipe uses).

use anyhow::{anyhow, ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

const MAX_REDIRECTS: usize = 5;

fn agent() -> ureq::Agent {
    // One agent for the process: its connection pool is shared, so the
    // small fetches of a check (channel, signature, revocation list)
    // reuse connections instead of a fresh TLS session each.
    // Redirects are handled manually so we can block https:// -> http://
    // downgrades and reject non-http(s) schemes.
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT
        .get_or_init(|| {
            ureq::AgentBuilder::new()
                .redirects(0)
                .timeout_connect(Duration::from_secs(30))
                .timeout_read(Duration::from_secs(60))
                .user_agent("recupdate")
                .build()
        })
        .clone()
}

fn url_scheme(url: &str) -> Option<&str> {
    let colon = url.find(':')?;
    let scheme = &url[..colon];
    if scheme.is_empty()
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return None;
    }
    Some(scheme)
}

fn validate_http_scheme(url: &str) -> std::result::Result<bool, anyhow::Error> {
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("https://") {
        Ok(true)
    } else if lower.starts_with("http://") {
        Ok(false)
    } else {
        Err(anyhow::Error::new(NetError::Transport {
            url: url.to_owned(),
            text: "unsupported URL scheme (expected https:// or http://)".to_owned(),
        }))
    }
}

fn resolve_redirect(base: &str, location: &str) -> std::result::Result<String, anyhow::Error> {
    let loc = location.trim();
    if loc.is_empty() {
        return Err(anyhow::Error::new(NetError::Transport {
            url: base.to_owned(),
            text: "empty redirect Location header".to_owned(),
        }));
    }
    if loc.starts_with("//") {
        let scheme = url_scheme(base).unwrap_or("https");
        return Ok(format!("{scheme}:{loc}"));
    }
    // Check if `loc` already has an explicit scheme (before any '/', '?', '#').
    let before_delim = loc.split(['/', '?', '#']).next().unwrap_or("");
    if before_delim.contains(':') {
        return Ok(loc.to_owned());
    }
    let Some(scheme_end) = base.find("://") else {
        return Err(anyhow::Error::new(NetError::Transport {
            url: base.to_owned(),
            text: "invalid base URL for redirect".to_owned(),
        }));
    };
    let after_scheme = &base[scheme_end + 3..];
    let (authority, path_part) = match after_scheme.find('/') {
        Some(idx) => (&after_scheme[..idx], &after_scheme[idx..]),
        None => (after_scheme, "/"),
    };
    let origin = format!("{}://{authority}", &base[..scheme_end]);
    if loc.starts_with('/') {
        return Ok(format!("{origin}{loc}"));
    }
    let clean_path = path_part.split(['?', '#']).next().unwrap_or("/");
    let dir = match clean_path.rfind('/') {
        Some(idx) => &clean_path[..=idx],
        None => "/",
    };
    Ok(format!("{origin}{dir}{loc}"))
}

enum CallError {
    Status(u16, String),
    Transport(anyhow::Error),
    Refused(anyhow::Error),
}

fn call_following_redirects(
    url: &str,
    range: Option<&str>,
) -> std::result::Result<ureq::Response, CallError> {
    let mut require_https = validate_http_scheme(url).map_err(CallError::Refused)?;
    let mut current = url.to_owned();
    let agent = agent();

    for hops in 0..=MAX_REDIRECTS {
        let mut req = agent.get(&current);
        if let Some(r) = range {
            req = req.set("Range", r);
        }
        let response = match req.call() {
            Ok(r) => r,
            Err(ureq::Error::Status(code, _)) => return Err(CallError::Status(code, current)),
            Err(other) => return Err(CallError::Transport(describe(other, &current))),
        };
        let status = response.status();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if hops == MAX_REDIRECTS {
                return Err(CallError::Refused(anyhow::Error::new(
                    NetError::Transport {
                        url: current,
                        text: format!("too many redirects (limit {MAX_REDIRECTS})"),
                    },
                )));
            }
            let Some(location) = response.header("Location") else {
                return Err(CallError::Status(status, current));
            };
            let next = resolve_redirect(&current, location).map_err(CallError::Refused)?;
            let next_is_https = validate_http_scheme(&next).map_err(CallError::Refused)?;
            if require_https && !next_is_https {
                return Err(CallError::Refused(anyhow::Error::new(
                    NetError::Transport {
                        url: next,
                        text: "refused redirect downgrade from https:// to http://".to_owned(),
                    },
                )));
            }
            if next_is_https {
                require_https = true;
            }
            current = next;
            continue;
        }
        return Ok(response);
    }
    unreachable!()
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
    let response = match call_following_redirects(url, None) {
        Ok(r) => r,
        Err(CallError::Status(code, req_url)) => {
            return Err(anyhow::Error::new(NetError::Status { url: req_url, code }));
        }
        Err(CallError::Transport(err) | CallError::Refused(err)) => return Err(err),
    };
    let take_limit = limit
        .checked_add(1)
        .ok_or_else(|| anyhow!("invalid download limit {limit}"))?;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(take_limit)
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading {url}"))?;
    ensure!(
        bytes.len() as u64 <= limit,
        "{url} is larger than the {limit} byte limit"
    );
    Ok(bytes)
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

/// Download `url` to `part`, resuming with a Range request when `part` exists. The file ends at
/// exactly `size` bytes. `progress(done)` is called as bytes arrive. Returns the SHA-256 of
/// the complete file (the resume prefix hashed from disk, the rest while it arrives), so
/// callers need not read the file back to verify it.
///
/// A connection that is cut or stands still is tried again after each of [`PAUSES`]. They are
/// counted from the first again when another twentieth of the file has arrived, so a server that
/// sends almost nothing each time does not keep this going.
pub fn download(
    url: &str,
    part: &Path,
    size: u64,
    progress: &mut dyn FnMut(u64),
) -> Result<String> {
    let length = || fs::metadata(part).map(|m| m.len()).unwrap_or(0);
    let mut hashed = (0, Sha256::new());
    let mut counted_at = length();
    let mut tries = 0;
    loop {
        let error = match attempt(url, part, size, &mut hashed, progress) {
            Ok(sha256) => return Ok(sha256),
            Err(Fail::Final(error)) => return Err(error),
            Err(Fail::Cut(error)) => error,
        };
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

/// One try of [`download`]. `hashed` is how much of `part` the tries before it have hashed.
fn attempt(
    url: &str,
    part: &Path,
    size: u64,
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
    let range_header = (have > 0).then(|| format!("bytes={have}-"));
    let response = match call_following_redirects(url, range_header.as_deref()) {
        Ok(r) => r,
        Err(CallError::Status(416, _)) if have > 0 => {
            // The partial file does not fit what the server has; start over.
            fs::remove_file(part)?;
            return attempt(url, part, size, hashed, progress);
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
    let resumed = response.status() == 206;
    let mut file = if resumed {
        fs::OpenOptions::new().append(true).create(true).open(part)?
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
    let take_limit = size
        .checked_sub(have)
        .and_then(|d| d.checked_add(1))
        .ok_or_else(|| Fail::Final(anyhow!("invalid download size {size}")))?;
    let mut reader = response.into_reader().take(take_limit);
    let mut done = have;
    let mut buf = vec![0u8; 256 * 1024];
    let mut last = Instant::now();
    loop {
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
