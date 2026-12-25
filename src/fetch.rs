//! Downloading one big file from a vendor or mirror (an ISO, a restore image) over several
//! connections at once. Many servers, and the long way to them, limit each connection: archive.org
//! gives one 0.5 to 2 MB/s.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use reqwest::StatusCode;

use crate::log;

const CONNECTIONS: usize = 8;
const PIECE: u64 = 16 << 20;
/// Tries in a row without `PROGRESS` more of a piece before the download gives up.
const ATTEMPTS: u32 = 5;
const PROGRESS: u64 = 1 << 20;
/// The longest a server's Retry-After is followed, in seconds.
const MAX_WAIT: u64 = 120;

/// Where a file comes from, and how patiently.
struct Source {
    http: reqwest::Client,
    url: String,
    size: u64,
    /// The server's ETag, to be told when the file changes there.
    etag: String,
    /// What the file is, so pieces of two versions of it never mix.
    version: String,
    piece: u64,
    pause: Duration,
    /// How long a connection the server turned away stays closed, while another works.
    rest: Duration,
    /// The longest wait for an answer to begin, and for more of it.
    first: Duration,
    stall: Duration,
    /// How long all connections together may bring nothing before the download gives up.
    patience: Duration,
}

/// Download `url` to `part` over several connections, continuing what an earlier call left in
/// `.pieces` beside it. `sha256`, if known, lets another mirror continue it too; checking it is up to
/// the caller. False for the caller to download it its own way: that already began (`part` exists),
/// or the server doesn't send parts of the file.
pub fn in_pieces(url: &str, part: &Path, sha256: Option<&str>) -> Result<bool> {
    if part.exists() {
        return Ok(false);
    }
    let to = part.with_extension("pieces");
    tokio::runtime::Runtime::new()?.block_on(async {
        let http = reqwest::Client::builder()
            .user_agent(concat!("agentpc/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(30))
            .build()?;
        let (size, etag) = match probe(&http, url).await {
            Ok(Some(found)) => found,
            // Not the moment to begin again another way.
            Err(e) if list_of(&to).exists() => return Err(e),
            _ => return Ok(false),
        };
        let source = Source {
            http,
            url: url.into(),
            size,
            version: sha256.unwrap_or(&etag).into(),
            etag,
            piece: PIECE,
            pause: Duration::from_secs(1),
            rest: Duration::from_secs(30),
            first: Duration::from_secs(60),
            stall: Duration::from_secs(20),
            patience: Duration::from_secs(300),
        };
        fetch(&source, &to).await?;
        std::fs::rename(&to, part)?;
        Ok(true)
    })
}

/// The file's size and ETag (empty if it has none), if the server sends parts of it.
async fn probe(http: &reqwest::Client, url: &str) -> Result<Option<(u64, String)>> {
    let ask = http.get(url).header("Range", "bytes=0-0").send();
    let r = tokio::time::timeout(Duration::from_secs(60), ask).await??;
    if passing(r.status()) {
        bail!("the server answered {}", r.status());
    }
    if r.status() != StatusCode::PARTIAL_CONTENT {
        return Ok(None);
    }
    Ok(size_and_etag(&r))
}

/// Whether another try may get a better answer.
fn passing(status: StatusCode) -> bool {
    status.is_server_error()
        || [StatusCode::REQUEST_TIMEOUT, StatusCode::TOO_MANY_REQUESTS].contains(&status)
}

fn size_and_etag(r: &reqwest::Response) -> Option<(u64, String)> {
    let text = |name| r.headers().get(name).and_then(|v| v.to_str().ok());
    let size = text("content-range")?.strip_prefix("bytes 0-0/")?;
    // A weak one says nothing about the bytes.
    let etag = text("etag").filter(|e| e.starts_with('"'));
    Some((size.parse().ok()?, etag.unwrap_or_default().into()))
}

/// The list of finished pieces kept beside an unfinished file: a line that says what they are
/// pieces of, then their numbers.
fn list_of(to: &Path) -> PathBuf {
    let mut p = to.as_os_str().to_owned();
    p.push(".list");
    p.into()
}

/// Which pieces `list` has, if it is of the same file (`header`).
fn finished(list: &str, header: &str, pieces: usize) -> Option<Vec<bool>> {
    let mut done = vec![false; pieces];
    // The last line may be cut short.
    let mut lines = list
        .split_inclusive('\n')
        .filter_map(|l| l.strip_suffix('\n'));
    if lines.next()? != header {
        return None;
    }
    for i in lines {
        *done.get_mut(i.parse::<usize>().ok()?)? = true;
    }
    Some(done)
}

async fn fetch(source: &Source, to: &Path) -> Result<()> {
    use std::io::Write;
    let list_path = list_of(to);
    let header = format!("{} {} {}", source.size, source.piece, source.version);
    let pieces = usize::try_from(source.size.div_ceil(source.piece))?;
    let kept = std::fs::read_to_string(&list_path)
        .ok()
        .filter(|_| to.is_file())
        .and_then(|l| finished(&l, &header, pieces));
    let done = kept.unwrap_or_else(|| vec![false; pieces]);
    // Written anew, without a line cut short.
    let mut list = File::create(&list_path)?;
    let mut lines = header + "\n";
    for (i, _) in done.iter().enumerate().filter(|(_, d)| **d) {
        lines += &format!("{i}\n");
    }
    list.write_all(lines.as_bytes())?;
    let list = Mutex::new(list);
    let file = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(to)?;
    file.set_len(source.size)?;

    let todo: Vec<usize> = (0..pieces).filter(|i| !done[*i]).collect();
    let have: u64 = (0..pieces)
        .filter(|i| done[*i])
        .map(|i| len(source, i))
        .sum();
    if have > 0 {
        log!(
            "resuming: {:.2} of {:.2} GB already downloaded",
            have as f64 / 1e9,
            source.size as f64 / 1e9
        );
    }
    let got = AtomicU64::new(have);
    let left = Mutex::new(Left {
        pieces: todo
            .into_iter()
            .rev()
            .map(|i| (i, i as u64 * source.piece))
            .collect(),
        open: 0,
        why: String::new(),
    });
    let save = |i: usize| {
        tokio::task::block_in_place(|| -> Result<()> {
            // On disk before the list says so, or a crash could leave a hole in the file.
            file.sync_data()?;
            list.lock()
                .unwrap()
                .write_all(format!("{i}\n").as_bytes())?;
            Ok(())
        })
    };
    let mut workers: FuturesUnordered<_> = (0..CONNECTIONS)
        .map(|_| worker(source, &left, &file, &got, &save))
        .collect();
    // Without waiting for those that rest once all is there.
    let all = async {
        while got.load(Ordering::Relaxed) < source.size
            && let Some(ended) = workers.next().await
        {
            ended?;
        }
        anyhow::Ok(())
    };
    tokio::select! {
        ended = all => ended?,
        e = silence(source, &left, &got) => return Err(e),
    }
    drop(workers);
    std::fs::remove_file(&list_path)?;
    Ok(())
}

/// What is left to download.
struct Left {
    /// The pieces no connection has, and where in the file each goes on.
    pieces: Vec<(usize, u64)>,
    /// Connections at work on the others.
    open: usize,
    /// What went wrong last.
    why: String,
}

/// Returns once nothing has come for `patience`: connections that take turns to fail could
/// otherwise go on for ever. Says so well before.
async fn silence(source: &Source, left: &Mutex<Left>, got: &AtomicU64) -> anyhow::Error {
    let mut seen = got.load(Ordering::Relaxed);
    let mut quiet = 0;
    loop {
        tokio::time::sleep(source.patience / 10).await;
        let now = got.load(Ordering::Relaxed);
        if now != seen {
            (seen, quiet) = (now, 0);
            continue;
        }
        quiet += 1;
        let why = left.lock().unwrap().why.clone();
        let so_far = format!(
            "nothing has come for {} s{}",
            (source.patience * quiet / 10).as_secs(),
            if why.is_empty() {
                why
            } else {
                format!(" ({why})")
            }
        );
        if quiet == 10 {
            return anyhow!("{so_far}");
        }
        if quiet % 3 == 1 {
            log!("  {so_far}; still trying");
        }
    }
}

fn len(source: &Source, i: usize) -> u64 {
    source.piece.min(source.size - i as u64 * source.piece)
}

/// Download pieces until none is left. A connection the server turns away gives its piece back
/// and rests while another one works: the server may not take this many.
async fn worker(
    source: &Source,
    left: &Mutex<Left>,
    file: &File,
    got: &AtomicU64,
    save: &impl Fn(usize) -> Result<()>,
) -> Result<()> {
    loop {
        let (i, mut at) = {
            let mut left = left.lock().unwrap();
            let Some(next) = left.pieces.pop() else {
                return Ok(());
            };
            left.open += 1;
            next
        };
        match piece(source, left, i, &mut at, file, got).await? {
            Some(rest) => tokio::time::sleep(rest).await,
            None => {
                save(i)?;
                left.lock().unwrap().open -= 1;
            }
        }
    }
}

/// Download piece `i` from `at`, continuing where a dropped connection stopped. How long to rest
/// if it was given back.
async fn piece(
    source: &Source,
    left: &Mutex<Left>,
    i: usize,
    at: &mut u64,
    file: &File,
    got: &AtomicU64,
) -> Result<Option<Duration>> {
    let end = i as u64 * source.piece + len(source, i);
    let mut failures = 0;
    let mut best = *at;
    while *at < end {
        let Err(e) = rest(source, at, end, file, got).await else {
            continue;
        };
        if e.is::<Refused>() {
            return Err(e);
        }
        if *at >= best + PROGRESS {
            best = *at;
            failures = 0;
        }
        failures += 1;
        left.lock().unwrap().why = e.to_string();
        let busy = e.downcast_ref::<Busy>();
        let wait = busy.and_then(|b| b.retry_after).unwrap_or_default();
        if busy.is_some() || failures == ATTEMPTS {
            let mut left = left.lock().unwrap();
            if left.open > 1 {
                left.open -= 1;
                left.pieces.push((i, *at));
                return Ok(Some(wait.max(source.rest)));
            }
        }
        if failures == ATTEMPTS {
            return Err(e);
        }
        tokio::time::sleep(wait.max(source.pause * (1 << (failures - 1)))).await;
    }
    Ok(None)
}

/// The server has no time for this request now.
#[derive(Debug)]
struct Busy {
    status: StatusCode,
    retry_after: Option<Duration>,
}

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the server answered {}", self.status)
    }
}

impl std::error::Error for Busy {}

/// An answer that another try won't change.
#[derive(Debug)]
struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// Download from `at` to `end` in one request, moving `at` along with what is written.
async fn rest(source: &Source, at: &mut u64, end: u64, file: &File, got: &AtomicU64) -> Result<()> {
    let mut ask = source
        .http
        .get(&source.url)
        .header("Range", format!("bytes={at}-{}", end - 1));
    if !source.etag.is_empty() {
        ask = ask.header("If-Range", &source.etag);
    }
    let stalled = "the server went silent";
    let r = tokio::time::timeout(source.first, ask.send())
        .await
        .context(stalled)??;
    let status = r.status();
    if passing(status) {
        // The few servers that give a date are asked again as if they had said nothing.
        let after = r.headers().get("retry-after");
        let after = after.and_then(|v| v.to_str().ok()?.trim().parse().ok());
        bail!(Busy {
            status,
            retry_after: after.map(|s: u64| Duration::from_secs(s.min(MAX_WAIT))),
        });
    }
    let range = format!("bytes {at}-{}/{}", end - 1, source.size);
    let sent = r.headers().get("content-range");
    if status != StatusCode::PARTIAL_CONTENT || sent.is_none_or(|v| v != range.as_str()) {
        bail!(Refused(format!(
            "the server answered {status}, not with the part of the file asked for; \
             it may have changed there"
        )));
    }
    let mut stream = r.bytes_stream();
    // Network chunks are a few KB.
    let mut block = Vec::with_capacity(PROGRESS as usize);
    loop {
        let chunk = tokio::time::timeout(source.stall, stream.next()).await;
        let more = match &chunk {
            Ok(Some(Ok(bytes))) => {
                if *at + (block.len() + bytes.len()) as u64 > end {
                    bail!(Refused("the server sent more than was asked for".into()));
                }
                block.extend_from_slice(bytes);
                true
            }
            _ => false,
        };
        if !block.is_empty() && (!more || block.len() as u64 >= PROGRESS) {
            tokio::task::block_in_place(|| file.write_all_at(&block, *at))
                .map_err(|e| Refused(format!("write the download: {e}")))?;
            let n = block.len() as u64;
            *at += n;
            let before = got.fetch_add(n, Ordering::Relaxed);
            // A progress line every ~5% of the whole download.
            if (before + n) * 20 / source.size > before * 20 / source.size {
                log!("  {:>3}%", (before + n) * 100 / source.size);
            }
            block.clear();
        }
        match chunk.context(stalled)? {
            Some(bytes) => bytes?,
            None if *at < end => bail!("the connection ended early"),
            None => return Ok(()),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, Write};
    use std::sync::atomic::AtomicUsize;

    /// A server on this computer for `content`, that does to the nth request what `answer` says
    /// (`None`: answers it well). Its address, and the ranges asked for.
    fn serve(
        content: Vec<u8>,
        answer: impl Fn(usize) -> Option<String> + Send + 'static,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/file", listener.local_addr().unwrap());
        let asked = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let seen = asked.clone();
        std::thread::spawn(move || {
            for (n, stream) in listener.incoming().enumerate() {
                let mut stream = stream.unwrap();
                let lines = std::io::BufReader::new(&stream).lines();
                let range = lines
                    .map(|l| l.unwrap().to_ascii_lowercase())
                    .take_while(|l| !l.is_empty())
                    .filter_map(|l| l.strip_prefix("range: bytes=").map(String::from))
                    .last()
                    .unwrap();
                let (a, b) = range.split_once('-').unwrap();
                let (a, b): (usize, usize) = (a.parse().unwrap(), b.parse().unwrap());
                seen.lock().unwrap().push(range.clone());
                let head = |len| {
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nETag: \"v1\"\r\nConnection: close\r\n\
                         Content-Range: bytes {a}-{b}/{}\r\nContent-Length: {len}\r\n\r\n",
                        content.len()
                    )
                };
                let (head, body) = match answer(n).as_deref() {
                    None => (head(b + 1 - a), &content[a..=b]),
                    // Half of it, then the connection ends.
                    Some("cut") => (head(b + 1 - a), &content[a..(a + b).div_ceil(2)]),
                    Some(status) => (
                        format!(
                            "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                        ),
                        &content[..0],
                    ),
                };
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body);
            }
        });
        (url, asked)
    }

    fn get(url: &str, to: &Path) -> Result<bool> {
        get_resting(url, to, Duration::from_millis(20))
    }

    fn get_resting(url: &str, to: &Path, rest: Duration) -> Result<bool> {
        tokio::runtime::Runtime::new()?.block_on(async {
            let http = reqwest::Client::builder().no_proxy().build()?;
            let Some((size, etag)) = probe(&http, url).await? else {
                return Ok(false);
            };
            let source = Source {
                http,
                url: url.into(),
                size,
                version: etag.clone(),
                etag,
                piece: 1000,
                pause: Duration::ZERO,
                rest,
                first: Duration::from_secs(5),
                stall: Duration::from_secs(5),
                patience: Duration::from_secs(5),
            };
            fetch(&source, to).await.map(|()| true)
        })
    }

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agentpc-fetch-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn content() -> Vec<u8> {
        (0..12_345u32).map(|i| (i * 7 / 3) as u8).collect()
    }

    #[test]
    fn a_file_is_whole_although_connections_drop() {
        let dir = folder("drops");
        let to = dir.join("f");
        let (url, _) = serve(content(), |n| match n {
            0 => None,
            n if n % 3 == 0 => Some("cut".into()),
            n if n % 7 == 0 => Some("503 Busy".into()),
            _ => None,
        });
        assert!(get(&url, &to).unwrap());
        assert!(std::fs::read(&to).unwrap() == content());
        assert!(!list_of(&to).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_later_call_gets_only_what_is_missing() {
        let dir = folder("resume");
        let to = dir.join("f");
        // After the first question and one piece for each connection, so at least one is noted.
        let (url, _) = serve(content(), |n| (n > CONNECTIONS).then(|| "404 Gone".into()));
        assert!(get(&url, &to).is_err());
        let kept = std::fs::read_to_string(list_of(&to)).unwrap();
        let kept = kept.lines().count() - 1;
        assert!((1..=CONNECTIONS).contains(&kept), "{kept}");
        // Cut short while the 12th piece was noted: it doesn't count as the second.
        let mut list = File::options().append(true).open(list_of(&to)).unwrap();
        list.write_all(b"1").unwrap();
        let (url, asked) = serve(content(), |_| None);
        assert!(get(&url, &to).unwrap());
        assert!(std::fs::read(&to).unwrap() == content());
        assert_eq!(asked.lock().unwrap().len(), 1 + 13 - kept);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_file_that_changed_is_started_over() {
        for (list, kept) in [
            ("12345 1000 \"v1\"\n0\n12\n", Some(vec![0, 12])),
            ("12345 1000 \"v1\"\n0\n12", Some(vec![0])),
            ("12345 1000 \"v2\"\n0\n", None),
            ("12345 1000 \"v1\"\n13\n", None),
            ("12345 1000", None),
            ("", None),
        ] {
            let done = finished(list, "12345 1000 \"v1\"", 13).map(|d| {
                let all = d.iter().enumerate().filter(|(_, d)| **d);
                all.map(|(i, _)| i).collect::<Vec<_>>()
            });
            assert_eq!(done, kept, "{list:?}");
        }
    }

    #[test]
    fn a_server_without_ranges_is_left_to_the_caller() {
        let dir = folder("whole");
        let to = dir.join("f");
        for status in ["200 OK", "403 Forbidden"] {
            let (url, _) = serve(content(), move |_| Some(status.into()));
            assert!(!get(&url, &to).unwrap());
            assert!(!to.exists() && !list_of(&to).exists());
        }
        // One that stops doing them midway (the file changed there) is an error.
        let (url, _) = serve(content(), |n| (n > 3).then(|| "200 OK".into()));
        assert!(get(&url, &to).unwrap_err().to_string().contains("changed"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A server for `content` that turns away whoever comes while it serves `limit` others.
    fn busy_server(content: Vec<u8>, limit: usize) -> (String, std::sync::Arc<AtomicUsize>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/file", listener.local_addr().unwrap());
        let refused = std::sync::Arc::new(AtomicUsize::new(0));
        let (content, count) = (std::sync::Arc::new(content), refused.clone());
        std::thread::spawn(move || {
            let serving = std::sync::Arc::new(AtomicUsize::new(0));
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let (content, serving, count) = (content.clone(), serving.clone(), count.clone());
                std::thread::spawn(move || {
                    let mut lines = std::io::BufReader::new(&stream)
                        .lines()
                        .map_while(|l| l.ok());
                    let range = lines
                        .by_ref()
                        .take_while(|l| !l.is_empty())
                        .filter_map(|l| {
                            let l = l.to_ascii_lowercase();
                            l.strip_prefix("range: bytes=").map(String::from)
                        });
                    // A connection given up on.
                    let Some(range) = range.last() else {
                        return;
                    };
                    let (a, b) = range.split_once('-').unwrap();
                    let (a, b): (usize, usize) = (a.parse().unwrap(), b.parse().unwrap());
                    let full = serving.fetch_add(1, Ordering::SeqCst) >= limit;
                    let reply = if full {
                        count.fetch_add(1, Ordering::SeqCst);
                        b"HTTP/1.1 503 Busy\r\nRetry-After: 1\r\nConnection: close\r\n\
                          Content-Length: 0\r\n\r\n"
                            .to_vec()
                    } else {
                        std::thread::sleep(Duration::from_millis(30));
                        let head = format!(
                            "HTTP/1.1 206 Partial Content\r\nConnection: close\r\n\
                             Content-Range: bytes {a}-{b}/{}\r\nContent-Length: {}\r\n\r\n",
                            content.len(),
                            b + 1 - a
                        );
                        [head.as_bytes(), &content[a..=b]].concat()
                    };
                    // Free again before the answer is out, so the next one isn't turned away.
                    serving.fetch_sub(1, Ordering::SeqCst);
                    let _ = stream.write_all(&reply);
                });
            }
        });
        (url, refused)
    }

    #[test]
    fn a_server_that_takes_few_connections_gets_few() {
        let dir = folder("busy");
        for limit in [1, 3] {
            let to = dir.join(limit.to_string());
            let (url, refused) = busy_server(content(), limit);
            assert!(get(&url, &to).unwrap());
            assert!(std::fs::read(&to).unwrap() == content());
            assert!(refused.load(Ordering::SeqCst) > 0);
        }
        // One that takes none is given up on.
        let (url, _) = serve(content(), |n| (n > 0).then(|| "503 Busy".into()));
        let e = get(&url, &dir.join("none")).unwrap_err().to_string();
        assert!(e.contains("503"), "{e}");
        // Also when it turns all away at once, and each new try finds the others at work again.
        let (url, _) = serve(content(), |n| {
            (n > 0).then(|| "503 Busy\r\nRetry-After: 1".into())
        });
        let began = std::time::Instant::now();
        let e = get_resting(&url, &dir.join("none"), Duration::from_secs(1)).unwrap_err();
        assert!(e.to_string().contains("503"), "{e}");
        assert!(
            began.elapsed() < Duration::from_secs(9),
            "{:?}",
            began.elapsed()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
