//! Small helpers: hex, time, atomic writes, PATH lookup.

use anyhow::{Context, Result};
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Seconds since 1970-01-01 UTC.
pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64
}

/// The current time as RFC 3339 in UTC, to the second.
pub fn now_rfc3339() -> String {
    rfc3339(now_secs())
}

/// Days since 1970-01-01 of a civil date (Howard Hinnant's algorithm).
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Seconds since 1970 of `YYYY-MM-DDTHH:MM:SSZ` (or a bare `YYYY-MM-DD`, at midnight UTC).
pub fn parse_rfc3339(text: &str) -> Option<i64> {
    let text = text.trim();
    let (date, time) = match text.split_once('T') {
        Some((date, time)) => (date, Some(time.strip_suffix('Z')?)),
        None => (text, None),
    };
    let mut d = date.split('-');
    let (y, m, day): (i64, i64, i64) = (d.next()?.parse().ok()?, d.next()?.parse().ok()?, d.next()?.parse().ok()?);
    if d.next().is_some() || !(1..=12).contains(&m) {
        return None;
    }
    let next_month = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    let length = days_from_civil(next_month.0, next_month.1, 1) - days_from_civil(y, m, 1);
    if !(1..=length).contains(&day) {
        return None;
    }
    let mut secs = days_from_civil(y, m, day) * 86400;
    if let Some(time) = time {
        let time = time.split('.').next()?;
        let mut t = time.split(':');
        let (h, min, s): (i64, i64, i64) = (t.next()?.parse().ok()?, t.next()?.parse().ok()?, t.next()?.parse().ok()?);
        if t.next().is_some()
            || !(0..=23).contains(&h)
            || !(0..=59).contains(&min)
            || !(0..=60).contains(&s)
        {
            return None;
        }
        secs += h * 3600 + min * 60 + s;
    }
    Some(secs)
}

/// `20 December 2026` for a time given as seconds since 1970.
pub fn human_date(secs: i64) -> String {
    const MONTHS: [&str; 12] = [
        "January", "February", "March", "April", "May", "June", "July", "August", "September",
        "October", "November", "December",
    ];
    let text = rfc3339(secs);
    let y = &text[0..4];
    let m: usize = text[5..7].parse().unwrap_or(1);
    let d: u32 = text[8..10].parse().unwrap_or(1);
    format!("{d} {} {y}", MONTHS[m.saturating_sub(1).min(11)])
}

/// RFC 3339 in UTC, to the second, of a time given as seconds since 1970.
pub fn rfc3339(secs: i64) -> String {
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Generate 8 random bytes encoded as 16 lowercase hex characters.
pub fn random_hex8() -> Result<String> {
    let mut buf = [0u8; 8];
    let mut done = 0usize;
    while done < buf.len() {
        // SAFETY: buf[done..] is valid writable memory for the duration of the call.
        let n = unsafe {
            libc::getrandom(
                buf[done..].as_mut_ptr().cast(),
                buf.len() - done,
                0,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            let mut f = fs::File::open("/dev/urandom").context("opening /dev/urandom")?;
            f.read_exact(&mut buf[done..])
                .context("reading /dev/urandom")?;
            break;
        }
        done += n as usize;
    }
    Ok(hex(&buf))
}

/// Open (or create) a dedicated 0600 lock file without following symlinks and
/// enforce mode 0600 via `fchmod` on the open descriptor.
pub fn open_lock_file(path: &Path) -> Result<fs::File> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    // SAFETY: `file` owns the open descriptor for the duration of the call.
    if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
        return Err(io::Error::last_os_error())
            .with_context(|| format!("chmod {}", path.display()));
    }
    Ok(file)
}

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

/// Write `bytes` to `path` through a random temporary file in the same folder
/// (`O_CREAT | O_EXCL | O_NOFOLLOW` + fd-based `fchmod`) and a rename.
pub fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let dir = path.parent().context("path has no folder")?;
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let name = path
        .file_name()
        .context("path has no name")?
        .to_string_lossy();
    let pid = std::process::id();
    let mut created: Option<(PathBuf, fs::File)> = None;
    for _ in 0..8 {
        let suffix = random_hex8()?;
        let cand = dir.join(format!(".{name}.tmp-{pid}-{suffix}"));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&cand)
        {
            Ok(file) => {
                created = Some((cand, file));
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err).with_context(|| format!("creating {}", cand.display()));
            }
        }
    }
    let (tmp, mut file) =
        created.with_context(|| format!("creating temporary file for {}", path.display()))?;
    let result = (|| -> Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        // SAFETY: `file` owns the open descriptor for the duration of the call.
        if unsafe { libc::fchmod(file.as_raw_fd(), mode) } != 0 {
            return Err(io::Error::last_os_error())
                .with_context(|| format!("chmod {}", tmp.display()));
        }
        drop(file);
        fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
        sync_dir(dir)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Make renames and removals in `dir` durable; a power cut can otherwise undo them.
pub fn sync_dir(dir: &Path) -> Result<()> {
    fs::File::open(dir)
        .and_then(|folder| folder.sync_all())
        .with_context(|| format!("syncing {}", dir.display()))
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

/// The environment's replacement for where the release keys, the channel, a release's files
/// or the list of withdrawn keys come from, with one warning line per variable and run.
pub fn env_source(name: &'static str) -> Option<std::ffi::OsString> {
    static SAID: std::sync::Mutex<Vec<&str>> = std::sync::Mutex::new(Vec::new());
    let value = std::env::var_os(name).filter(|v| !v.is_empty())?;
    if let Ok(mut said) = SAID.lock() {
        if !said.contains(&name) {
            said.push(name);
            eprintln!(
                "recupdate: warning: using {} from the environment ({name}), not the built-in one",
                value.to_string_lossy()
            );
        }
    }
    Some(value)
}

pub fn env_path(name: &str, default: &str) -> PathBuf {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(default))
}
