//! Sharing images through an OCI registry (ghcr.io by default).
//!
//! An image is pushed as an OCI artifact: the compressed qcow2 split into parts plus the
//! firmware vars. Only the disk travels: the RAM snapshot depends on the Mac's chip and
//! QEMU version, so it is recaptured after every pull.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use futures::{StreamExt, TryStreamExt};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use crate::host::Arch;
use crate::instance::{Image, Os, cache_dir, images_dir};
use crate::ops::run;
use crate::{image, log};

const DEFAULT_REPO: &str = "ghcr.io/pawanpaudel93/agentpc";
const ARTIFACT_TYPE: &str = "application/vnd.agentpc.image.v1";
const CONFIG_TYPE: &str = "application/vnd.agentpc.image.config.v1+json";
const PART_TYPE: &str = "application/vnd.agentpc.disk.qcow2.part";
const VARS_TYPE: &str = "application/vnd.agentpc.efi-vars";
// Small parts: on a flaky uplink a timeout costs one part, and retries skip parts already pushed.
const PART_SIZE: &str = "64m";
const PUSH_ATTEMPTS: u32 = 5;
const PARALLEL_DOWNLOADS: usize = 10;
/// Tries in a row without `PROGRESS` more of a part before a download gives up: over three
/// minutes of silence (see `Registry::stall`), or one of refusals.
const DOWNLOAD_ATTEMPTS: u32 = 7;
const PROGRESS: u64 = 1 << 20;
/// How much of a download is gathered before it is written to disk.
const WRITE_BLOCK: usize = 1 << 20;
/// Pushed parts are 64 MB and vars.fd is 64 MB; anything far larger is not an agentpc layer.
const MAX_LAYER: u64 = 512 << 20;
/// The image config is a small JSON document.
const MAX_CONFIG: u64 = 64 << 10;

/// The tag of an image, or of an OS's default one, for processors of type `arch`. ARM64 images came
/// first and have the plain name.
fn tag(arch: Arch, name: &str) -> String {
    match arch {
        Arch::Arm64 => name.into(),
        Arch::X86_64 => format!("{}-{name}", arch.dpkg()),
    }
}

/// One package for all images, tagged by image name (`<repo>:ubuntu-24.04`, and
/// `<repo>:amd64-ubuntu-24.04` for x86_64).
/// `AGENTPC_IMAGE_REPO` overrides the repo (e.g. a local test registry).
fn reference(tag: &str) -> String {
    let repo = std::env::var("AGENTPC_IMAGE_REPO").unwrap_or_else(|_| DEFAULT_REPO.into());
    format!("{repo}:{tag}")
}

/// Plain HTTP only for a registry on this Mac: `localhost` or a loopback address, with an
/// optional port. A name that merely starts with one (`localhost.example.com`) is remote.
fn plain_http(host: &str) -> bool {
    let name = match host.strip_prefix('[') {
        // [::1]:5000
        Some(rest) => rest.split_once(']').map_or(rest, |(h, _)| h),
        None => host.rsplit_once(':').map_or(host, |(h, port)| {
            if port.bytes().all(|b| b.is_ascii_digit()) {
                h
            } else {
                host
            }
        }),
    };
    name.eq_ignore_ascii_case("localhost")
        || name
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Publish the local image (maintainers). Uses `oras` and its stored login.
pub fn push(image: &Image) -> Result<()> {
    let os = image.os;
    if os == Os::Windows {
        bail!("Windows images can't be redistributed (Microsoft license); users build their own");
    }
    if os == Os::Macos {
        bail!("macOS images can't be redistributed (Apple license); users build their own");
    }
    let cmd = crate::setup::cmd_name();
    // Its tag already carries a date; pushing would add a second one.
    if image.pinned() {
        bail!("{image} is a dated published build; push the image it pins instead");
    }
    let oras = crate::qemu::which("oras")
        .context("oras not found; install it: https://oras.land/docs/installation")?;
    if !image.exists() {
        bail!("no {image} image to push; run: {cmd} image build {image}");
    }
    // Held while the work dir exists, so `clean` leaves a live push's parts alone.
    let _push = crate::instance::lock(
        &push_lock(image),
        Some(&format!("waiting for another push of {image} to finish")),
    )?;
    // The image lock while its disk, vars and info are copied out, so a snapshot, build or
    // pull can't swap one of them mid-way (the upload after works on the copies).
    let image_lock = crate::instance::image_lock(image)?;
    let mut info = image::read_info(image).with_context(|| {
        format!("{image} has no version info; run: {cmd} image snapshot {image}")
    })?;
    // The tag names this computer's processor type; a `~/.agentpc` can come from another one.
    image::require_host_arch(image, &info.arch)?;
    let work = cache_dir().join(format!("push-{image}"));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work)?;

    log!("compressing the {image} image");
    let disk = work.join("disk.qcow2");
    if image.t3os() {
        image::write_t3os_for_push(image, &disk)?;
    } else {
        image::compress(&image.disk(), &disk)?;
    }
    // Parts keep each blob small enough for reliable uploads and parallel downloads.
    let st = Command::new("split")
        .args(["-b", PART_SIZE, "-a", "3", "disk.qcow2", "disk.qcow2.part-"])
        .current_dir(&work)
        .status()?;
    if !st.success() {
        bail!("split failed");
    }
    std::fs::remove_file(&disk)?;
    std::fs::copy(image.vars(), work.join("vars.fd"))?;
    // Older images have no build date; stamp one so the pinned tag and the info agree.
    if info.built.is_empty() {
        info.built = crate::instance::local_date();
        image::write_info(image, &info)?;
    }
    let published = image::published_info(image, &info);
    std::fs::write(work.join("config.json"), serde_json::to_vec(&published)?)?;
    drop(image_lock);

    let mut parts: Vec<String> = std::fs::read_dir(&work)?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("disk.qcow2.part-"))
        .collect();
    parts.sort();
    // Only rolling tags go in the push: including the dated tag here would overwrite
    // an earlier publication after recapturing an image with the same build date.
    let name = tag(Arch::HOST, &image.to_string());
    let dated = format!("{name}-{}", info.built);
    let mut tags = vec![name];
    if image.version == os.default_version() {
        tags.push(tag(Arch::HOST, &os.to_string()));
    }
    let target = reference(&tags.join(","));
    let host = target.split('/').next().unwrap_or_default().to_string();
    let mut cmd = Command::new(&oras);
    cmd.current_dir(&work)
        .args(["push", &target, "--artifact-type", ARTIFACT_TYPE])
        .args(["--export-manifest", "manifest.json"]);
    // GitHub shows a ghcr package on the repo page only when the manifest names its source.
    cmd.arg("--annotation")
        .arg("org.opencontainers.image.source=https://github.com/pawanpaudel93/agentpc");
    cmd.arg("--config")
        .arg(format!("config.json:{CONFIG_TYPE}"));
    for p in &parts {
        cmd.arg(format!("{p}:{PART_TYPE}"));
    }
    cmd.arg(format!("vars.fd:{VARS_TYPE}"));
    if plain_http(&host) {
        cmd.arg("--plain-http");
    }
    log!("pushing {} ({} parts)", reference(&tags[0]), parts.len());
    // oras skips blobs the registry already has, so a retry only re-sends what failed.
    let mut attempt = 1;
    while !cmd.status().context("run oras")?.success() {
        if attempt == PUSH_ATTEMPTS {
            bail!(
                "oras push failed {PUSH_ATTEMPTS} times; the parts are kept in {} \
                 (check the network, or log in with: oras login {host})",
                work.display()
            );
        }
        attempt += 1;
        log!("push failed; retrying ({attempt}/{PUSH_ATTEMPTS})");
        std::thread::sleep(std::time::Duration::from_secs(5));
    }
    // Use the uploaded manifest's digest, not a rolling tag another publisher could move.
    let digest = file_sha256(&work.join("manifest.json")).context("hash pushed manifest")?;
    let repo = target.rsplit_once(':').context("bad push reference")?.0;
    if publish_dated_tag(&oras, repo, &dated, &digest, plain_http(&host))
        .context("rolling tags were published, but dated-tag publication failed; retry the push")?
    {
        tags.push(dated);
    } else {
        log!("kept existing :{dated}; it still pins its original publication");
    }
    std::fs::remove_dir_all(&work)?;
    log!("pushed {} as :{}", info.version, tags.join(", :"));
    Ok(())
}

/// Dated tags are write-once through agentpc. Registries without immutable-tag enforcement
/// still require publishers on different machines to serialize publication of a new date.
fn publish_dated_tag(
    oras: &Path,
    repo: &str,
    tag: &str,
    digest: &str,
    plain: bool,
) -> Result<bool> {
    // Check after pushing rolling tags, so even a previously empty repo now exists.
    let mut list = Command::new(oras);
    list.args(["repo", "tags", repo, "--format", "json"]);
    if plain {
        list.arg("--plain-http");
    }
    let output = list.output().context("list registry tags")?;
    if !output.status.success() {
        bail!(
            "could not check existing tags; refusing to write :{tag} (check network and oras login)"
        );
    }
    if !dated_tag_available(&output.stdout, tag)? {
        return Ok(false);
    }
    let at = format!("{repo}@sha256:{digest}");
    let mut cmd = Command::new(oras);
    cmd.args(["tag", &at, tag]);
    if plain {
        cmd.arg("--plain-http");
    }
    if !cmd.status().context("publish dated tag")?.success() {
        bail!("could not publish :{tag}");
    }
    Ok(true)
}

fn dated_tag_available(output: &[u8], tag: &str) -> Result<bool> {
    let value: Value = serde_json::from_slice(output).context("registry tag list is not JSON")?;
    let tags = value["tags"]
        .as_array()
        .context("registry tag list has no tags array")?;
    let mut available = true;
    for existing in tags {
        let existing = existing.as_str().context("registry tag is not a string")?;
        if existing == tag {
            available = false;
        }
    }
    Ok(available)
}

/// Held by a push of `image` (`clean` checks it before removing `cache/push-<image>`).
pub(crate) fn push_lock(image: &Image) -> PathBuf {
    cache_dir().join(format!(".push-{image}.lock"))
}

fn pull_dir(image: &Image) -> PathBuf {
    cache_dir().join(format!("pull-{image}"))
}

/// Download an image, then capture its RAM snapshot locally.
pub fn pull(image: &Image) -> Result<()> {
    crate::image::check_variant(image, crate::host::Arch::HOST)?;
    crate::setup::check_qemu_version()?;
    let _lock = crate::instance::image_lock(image)?;
    pull_locked(image)
}

/// `pull`, for a caller already holding the image lock.
pub(crate) fn pull_locked(image: &Image) -> Result<()> {
    if image.os == Os::Windows {
        bail!(
            "Windows images aren't published (Microsoft license); run: {} image build {image}",
            crate::setup::cmd_name()
        );
    }
    if image.os == Os::Macos {
        bail!(
            "macOS images aren't published (Apple license); run: {} image build {image}",
            crate::setup::cmd_name()
        );
    }
    if !image.instances()?.is_empty() {
        bail!("VMs of {image} depend on its current copy; rm them first");
    }
    let got = tokio::runtime::Runtime::new()?.block_on(download(image));
    if got.is_err() {
        // Drop the half-joined disk, but keep the verified parts: the next pull resumes
        // from them (`clean` removes them when no pull is running).
        let _ = std::fs::remove_file(image.disk().with_extension("qcow2.tmp"));
        if pull_dir(image).is_dir() {
            log!(
                "downloaded parts kept in {}; pull again to resume",
                pull_dir(image).display()
            );
        }
    }
    got?;
    image::snapshot_downloaded(image)
}

struct Ref {
    host: String,
    repo: String,
    tag: String,
}

fn parse(reference: &str) -> Result<Ref> {
    let (host, rest) = reference.split_once('/').context("bad image reference")?;
    let (repo, tag) = rest
        .rsplit_once(':')
        .context("image reference needs a tag")?;
    Ok(Ref {
        host: host.into(),
        repo: repo.into(),
        tag: tag.into(),
    })
}

async fn download(image: &Image) -> Result<()> {
    let at = reference(&tag(Arch::HOST, &image.to_string()));
    let r = parse(&at)?;
    let scheme = if plain_http(&r.host) { "http" } else { "https" };
    let base = format!("{scheme}://{}/v2/{}", r.host, r.repo);
    let http = reqwest::Client::builder()
        .user_agent(concat!("agentpc/", env!("CARGO_PKG_VERSION")))
        // Cap connect and per-read stalls, but set no total timeout: image layers are large
        // and a slow-but-progressing download must not be killed mid-stream.
        .connect_timeout(std::time::Duration::from_secs(30))
        .read_timeout(std::time::Duration::from_secs(60))
        .build()?;
    let token = anonymous_token(&http, &base, &r.repo).await?;
    let registry = Registry {
        http,
        base,
        repo: r.repo,
        token: tokio::sync::Mutex::new(token),
        pause: std::time::Duration::from_secs(1),
        stall: std::time::Duration::from_secs(20),
    };

    log!("fetching {at}");
    let manifest: Value = registry
        .get(&format!("manifests/{}", r.tag))
        .await
        .header("Accept", "application/vnd.oci.image.manifest.v1+json")
        .send()
        .await?
        .error_for_status()
        .with_context(|| format!("no image at {at}"))?
        .json()
        .await?;
    if manifest["artifactType"] != ARTIFACT_TYPE {
        bail!("{at} is not an agentpc image");
    }
    let config = Descriptor::of(&manifest["config"], MAX_CONFIG).context("bad image config")?;
    let config_bytes = fetch_bounded(
        registry.get(&format!("blobs/{}", config.digest)).await,
        &config,
    )
    .await
    .context("image config")?;
    let mut info: image::ImageInfo =
        serde_json::from_slice(&config_bytes).context("image config is not agentpc image info")?;
    image::require_host_arch(image, &info.arch)?;
    info.pulled_from = Some(at);
    log!("{} (built {} from {})", info.version, info.built, info.base);
    let layers = manifest["layers"]
        .as_array()
        .context("manifest has no layers")?;
    let total: u64 = layers.iter().filter_map(|l| l["size"].as_u64()).sum();

    let blobs = Blob::all(layers)?;

    // Parts kept from an earlier, interrupted pull are reused when their content still
    // matches this manifest's digest, and a part it stopped in is continued; anything else
    // there (another manifest's parts) goes.
    let work = pull_dir(image);
    std::fs::create_dir_all(&work)?;
    crate::instance::secure_home();
    for e in std::fs::read_dir(&work)?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !blobs.iter().any(|b| b.title == name || b.partial() == name) {
            let _ = std::fs::remove_file(e.path());
        }
    }
    let mut have = 0;
    let mut todo = Vec::new();
    for b in blobs {
        let path = work.join(&b.title);
        if path.is_file() && file_sha256(&path).is_some_and(|h| h == b.sha256) {
            have += b.size;
        } else {
            let _ = std::fs::remove_file(&path);
            have += partial_len(&work.join(b.partial()), b.size);
            todo.push(b);
        }
    }
    // Peak use: the parts plus the disk joined from them, less the parts already here.
    crate::ops::ensure_free_space(
        (2 * total).saturating_sub(have).div_ceil(1 << 30) + 1,
        &format!("download {image}"),
    )?;
    let done = AtomicU64::new(have);
    if have > 0 {
        log!(
            "resuming: {:.2} of {:.2} GB already downloaded",
            have as f64 / 1e9,
            total as f64 / 1e9
        );
    } else {
        log!("downloading {:.2} GB", total as f64 / 1e9);
    }
    futures::stream::iter(
        todo.iter()
            .map(|b| fetch_blob(&registry, b, &work, &done, total)),
    )
    .buffer_unordered(PARALLEL_DOWNLOADS)
    .try_collect::<Vec<()>>()
    .await?;

    // Reassemble the disk from this manifest's parts, in order.
    let mut parts: Vec<PathBuf> = layers
        .iter()
        .filter_map(|l| l["annotations"]["org.opencontainers.image.title"].as_str())
        .filter(|t| t.starts_with("disk.qcow2.part-"))
        .map(|t| work.join(t))
        .collect();
    parts.sort();
    if parts.is_empty() || !work.join("vars.fd").is_file() {
        bail!("image is missing its disk or vars");
    }
    std::fs::create_dir_all(images_dir())?;
    let disk_tmp = image.disk().with_extension("qcow2.tmp");
    let joined = disk_tmp.clone();
    tokio::task::spawn_blocking(move || join_parts(&parts, &joined)).await??;
    // The header first, before qemu-img opens the file (it would follow a backing file);
    // then the whole structure, so a corrupt download never replaces a working image.
    if let Err(e) = check_downloaded(&disk_tmp, &work.join("vars.fd")).and_then(|()| {
        run(
            "qemu-img",
            &["check", "-q", "-f", "qcow2", &disk_tmp.to_string_lossy()],
        )
        .context("the downloaded disk failed qemu-img check; the current image is kept")
    }) {
        let _ = std::fs::remove_file(&disk_tmp);
        return Err(e);
    }

    image::promote_files(
        &disk_tmp,
        &work.join("vars.fd"),
        &image.disk(),
        &image.vars(),
        &image.snapshot_files(),
    )?;
    image::write_info(image, &info)?;
    std::fs::remove_dir_all(&work)?;
    log!("{image} downloaded");
    Ok(())
}

/// Concatenate `parts` into `out`, in large blocks.
fn join_parts(parts: &[PathBuf], out: &Path) -> Result<()> {
    use std::io::{Read, Write};
    let mut to = std::fs::File::create(out)?;
    let mut buf = vec![0u8; WRITE_BLOCK];
    for p in parts {
        let mut from = std::fs::File::open(p)?;
        loop {
            match from.read(&mut buf)? {
                0 => break,
                n => to.write_all(&buf[..n])?,
            }
        }
    }
    Ok(())
}

/// Public ghcr.io packages still need an anonymous bearer token; local registries don't.
async fn anonymous_token(http: &reqwest::Client, base: &str, repo: &str) -> Result<Option<String>> {
    let probe = http
        .get(format!(
            "{}/",
            base.rsplit_once(&format!("/{repo}")).unwrap().0
        ))
        .send()
        .await?;
    if probe.status() != reqwest::StatusCode::UNAUTHORIZED {
        return Ok(None);
    }
    let challenge = probe
        .headers()
        .get("www-authenticate")
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default();
    let field = |k: &str| {
        challenge
            .split([',', ' '])
            .find_map(|kv| kv.strip_prefix(&format!("{k}=")))
            .map(|v| v.trim_matches('"').to_string())
    };
    let realm = field("realm").context("registry wants auth but sent no realm")?;
    let service = field("service").unwrap_or_default();
    let v: Value = http
        .get(realm)
        .query(&[
            ("service", service.as_str()),
            ("scope", &format!("repository:{repo}:pull")),
        ])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(v["token"]
        .as_str()
        .or(v["access_token"].as_str())
        .map(String::from))
}

/// Where an image is downloaded from.
struct Registry {
    http: reqwest::Client,
    /// `https://<host>/v2/<repo>`
    base: String,
    repo: String,
    token: tokio::sync::Mutex<Option<String>>,
    /// The wait before the first retry; each further one doubles it.
    pause: std::time::Duration,
    /// How long a part's connection may bring nothing before another is made. Continuing it costs
    /// little, and one such connection would hold up the whole download.
    stall: std::time::Duration,
}

impl Registry {
    async fn get(&self, path: &str) -> reqwest::RequestBuilder {
        let req = self.http.get(format!("{}/{path}", self.base));
        match &*self.token.lock().await {
            Some(t) => req.bearer_auth(t),
            None => req,
        }
    }

    /// A new token, for a download that outlasts the first one.
    async fn renew_token(&self) -> Result<()> {
        let mut token = self.token.lock().await;
        *token = anonymous_token(&self.http, &self.base, &self.repo).await?;
        Ok(())
    }
}

/// A manifest's reference to a blob: its digest and declared size.
struct Descriptor {
    digest: String,
    /// Hex sha256 the content must have (the digest without its `sha256:` prefix).
    sha256: String,
    size: u64,
}

impl Descriptor {
    fn of(d: &Value, max: u64) -> Result<Self> {
        let digest = d["digest"].as_str().context("no digest")?;
        let sha256 = digest
            .strip_prefix("sha256:")
            .context("only sha256 digests are supported")?;
        if sha256.len() != 64
            || !sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            bail!("malformed digest {digest}");
        }
        let size = d["size"].as_u64().context("no size")?;
        if size == 0 || size > max {
            bail!("declared size {size} is out of range");
        }
        Ok(Self {
            digest: digest.into(),
            sha256: sha256.into(),
            size,
        })
    }
}

/// One layer of an image manifest: a disk part or the vars.
struct Blob {
    title: String,
    digest: String,
    sha256: String,
    size: u64,
}

impl Blob {
    fn of(l: &Value) -> Result<Self> {
        let title = l["annotations"]["org.opencontainers.image.title"]
            .as_str()
            .context("layer without title")?;
        // Exactly the names a push makes. Anything looser could name another layer's
        // in-progress `.part` file and swap content after its checksum passed.
        let part = title
            .strip_prefix("disk.qcow2.part-")
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase()));
        if !part && title != "vars.fd" {
            bail!("bad layer title {title}");
        }
        let d = Descriptor::of(l, MAX_LAYER).with_context(|| format!("layer {title}"))?;
        Ok(Self {
            title: title.into(),
            digest: d.digest,
            sha256: d.sha256,
            size: d.size,
        })
    }

    /// The file it is downloaded to; under its own name it is whole and verified.
    fn partial(&self) -> String {
        format!("{}.part", self.title)
    }

    /// Every layer, each title once, with exactly one vars.fd and at least one disk part.
    fn all(layers: &[Value]) -> Result<Vec<Self>> {
        let blobs: Vec<Self> = layers.iter().map(Self::of).collect::<Result<_>>()?;
        let mut titles = std::collections::HashSet::new();
        for b in &blobs {
            if !titles.insert(b.title.as_str()) {
                bail!("layer {} appears twice", b.title);
            }
        }
        if !titles.contains("vars.fd") || titles.len() < 2 {
            bail!("image is missing its disk or vars");
        }
        Ok(blobs)
    }
}

/// A small blob in memory, never more than it declares, checked against its digest.
async fn fetch_bounded(req: reqwest::RequestBuilder, d: &Descriptor) -> Result<Vec<u8>> {
    let mut stream = req.send().await?.error_for_status()?.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        body.extend_from_slice(&chunk?);
        if body.len() as u64 > d.size {
            bail!("larger than its manifest says");
        }
    }
    let got: String = Sha256::digest(&body)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if got != d.sha256 {
        bail!("checksum mismatch");
    }
    Ok(body)
}

/// Hex sha256 of a file's content, or `None` if it can't be read.
pub(crate) fn file_sha256(p: &Path) -> Option<String> {
    use std::io::Read;
    let mut f = std::fs::File::open(p).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        match f.read(&mut buf).ok()? {
            0 => break,
            n => hasher.update(&buf[..n]),
        }
    }
    Some(
        hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    )
}

/// How much of a blob of `size` bytes an earlier download left in `part`: nothing if it is more
/// than the whole blob.
fn partial_len(part: &Path, size: u64) -> u64 {
    std::fs::metadata(part)
        .map(|m| m.len())
        .ok()
        .filter(|len| *len <= size)
        .unwrap_or(0)
}

/// Download a blob into `dir` through its `.part` file, so a file with its title is always whole.
/// A dropped connection is made again and continues where it stopped, as is the `.part` file of
/// an earlier download, whose bytes `done` already counts.
async fn fetch_blob(
    registry: &Registry,
    blob: &Blob,
    dir: &Path,
    done: &AtomicU64,
    total: u64,
) -> Result<()> {
    let part = dir.join(blob.partial());
    let mut to = Partial::open(&part, blob.size).await?;
    let mut kept = to.len > 0;
    let mut failures = 0;
    // The most any try got to: a server without ranges starts each one over.
    let mut best = to.len;
    loop {
        let error = match fetch_rest(registry, blob, &mut to, done, total).await {
            Ok(()) => {
                to.file.flush().await?;
                if to.sha256() == blob.sha256 {
                    break;
                }
                // What an earlier download left may be damaged, or another image's.
                if !std::mem::take(&mut kept) {
                    drop(to);
                    let _ = tokio::fs::remove_file(&part).await;
                    bail!("checksum mismatch for {}", blob.title);
                }
                to.restart(done).await?;
                continue;
            }
            Err(Stop::Refused(e)) => {
                drop(to);
                let _ = tokio::fs::remove_file(&part).await;
                return Err(e);
            }
            Err(Stop::Lost(e)) => e,
        };
        if to.len >= best + PROGRESS {
            best = to.len;
            failures = 0;
        }
        failures += 1;
        if failures == DOWNLOAD_ATTEMPTS {
            let _ = to.file.flush().await;
            return Err(error.context(format!("download {}", blob.title)));
        }
        log!(
            "  {} stopped ({}); trying again",
            blob.title,
            error.root_cause()
        );
        tokio::time::sleep(registry.pause * (1 << (failures - 1))).await;
    }
    drop(to);
    tokio::fs::rename(&part, dir.join(&blob.title)).await?;
    Ok(())
}

/// Why a blob's download stopped.
enum Stop {
    /// It may work on another try.
    Lost(anyhow::Error),
    Refused(anyhow::Error),
}

/// A blob's `.part` file, with the checksum of what is in it.
struct Partial {
    // Network chunks are a few KB, and each write to a tokio file is a trip to another thread.
    file: tokio::io::BufWriter<tokio::fs::File>,
    hasher: Sha256,
    len: u64,
}

impl Partial {
    async fn open(path: &Path, size: u64) -> Result<Self> {
        let mut file = tokio::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(partial_len(path, size) == 0)
            .open(path)
            .await?;
        let mut hasher = Sha256::new();
        let mut len = 0;
        let mut buf = vec![0u8; WRITE_BLOCK];
        loop {
            match file.read(&mut buf).await? {
                0 => break,
                n => {
                    hasher.update(&buf[..n]);
                    len += n as u64;
                }
            }
        }
        Ok(Self {
            file: tokio::io::BufWriter::with_capacity(WRITE_BLOCK, file),
            hasher,
            len,
        })
    }

    async fn restart(&mut self, done: &AtomicU64) -> std::io::Result<()> {
        self.file.seek(std::io::SeekFrom::Start(0)).await?;
        self.file.get_ref().set_len(0).await?;
        self.hasher = Sha256::new();
        done.fetch_sub(std::mem::take(&mut self.len), Ordering::Relaxed);
        Ok(())
    }

    fn sha256(&self) -> String {
        let hash = self.hasher.clone().finalize();
        hash.iter().map(|b| format!("{b:02x}")).collect()
    }
}

/// Download what `to` lacks of the blob, in one request.
async fn fetch_rest(
    registry: &Registry,
    blob: &Blob,
    to: &mut Partial,
    done: &AtomicU64,
    total: u64,
) -> Result<(), Stop> {
    use reqwest::StatusCode;
    if to.len == blob.size {
        return Ok(());
    }
    let mut req = registry.get(&format!("blobs/{}", blob.digest)).await;
    if to.len > 0 {
        req = req.header("Range", format!("bytes={}-", to.len));
    }
    let stalled = |_| Stop::Lost(anyhow::anyhow!("nothing came for a while"));
    let resp = tokio::time::timeout(registry.stall, req.send())
        .await
        .map_err(stalled)?
        .map_err(|e| Stop::Lost(e.into()))?;
    let status = resp.status();
    if status == StatusCode::UNAUTHORIZED {
        registry.renew_token().await.map_err(Stop::Lost)?;
    }
    let resp = resp.error_for_status().map_err(|e| {
        let passing = status.is_server_error()
            || [
                StatusCode::UNAUTHORIZED,
                StatusCode::REQUEST_TIMEOUT,
                StatusCode::TOO_MANY_REQUESTS,
            ]
            .contains(&status);
        let stop = if passing { Stop::Lost } else { Stop::Refused };
        stop(e.into())
    })?;
    let disk = |e: std::io::Error| Stop::Refused(e.into());
    if to.len > 0 {
        let continues = status == StatusCode::PARTIAL_CONTENT
            && resp
                .headers()
                .get("content-range")
                .and_then(|h| h.to_str().ok())
                .is_some_and(|h| h.starts_with(&format!("bytes {}-", to.len)));
        if !continues {
            if status == StatusCode::PARTIAL_CONTENT {
                return Err(Stop::Refused(anyhow::anyhow!(
                    "the registry sent another range of {} than asked for",
                    blob.title
                )));
            }
            // The whole blob, from a server that doesn't do ranges.
            to.restart(done).await.map_err(disk)?;
        }
    }
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = tokio::time::timeout(registry.stall, stream.next())
        .await
        .map_err(stalled)?
    {
        let chunk = chunk.map_err(|e| Stop::Lost(e.into()))?;
        // Never more than the manifest declared: a server streaming without end would
        // otherwise fill the disk before the checksum could catch it.
        if to.len + chunk.len() as u64 > blob.size {
            return Err(Stop::Refused(anyhow::anyhow!(
                "{} is larger than its manifest says; not downloading it",
                blob.title
            )));
        }
        to.hasher.update(&chunk);
        to.file.write_all(&chunk).await.map_err(disk)?;
        to.len += chunk.len() as u64;
        let before = done.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        let after = before + chunk.len() as u64;
        // A progress line every ~5% of the whole download.
        if total > 0 && (after * 20 / total) > (before * 20 / total) {
            log!("  {:>3}%", after * 100 / total);
        }
    }
    if to.len < blob.size {
        return Err(Stop::Lost(anyhow::anyhow!("the connection ended early")));
    }
    Ok(())
}

/// A downloaded image must stand alone. A qcow2 can name a backing file or an external data
/// file, and QEMU opens whatever it names on this Mac: an image that does could read host
/// files into the guest. Only the header is read, so nothing it names gets opened.
fn check_downloaded(disk: &Path, vars: &Path) -> Result<()> {
    use std::io::Read;
    let mut header = [0u8; 104];
    let n = std::fs::File::open(disk)?.take(104).read(&mut header)?;
    check_qcow2_header(&header[..n])?;
    let vars_len = std::fs::metadata(vars)?.len();
    if vars_len == 0 || vars_len > 256 << 20 {
        bail!("the image's vars.fd is {vars_len} bytes; not using it");
    }
    Ok(())
}

fn check_qcow2_header(h: &[u8]) -> Result<()> {
    let be32 = |o: usize| u32::from_be_bytes(h[o..o + 4].try_into().unwrap());
    let be64 = |o: usize| u64::from_be_bytes(h[o..o + 8].try_into().unwrap());
    if h.len() < 72 || h[..4] != *b"QFI\xfb" {
        bail!("the downloaded disk is not a qcow2 image");
    }
    let version = be32(4);
    if !(2..=3).contains(&version) {
        bail!("the downloaded disk is qcow2 version {version}; expected 2 or 3");
    }
    if be64(8) != 0 || be32(16) != 0 {
        bail!("the downloaded disk names a backing file; refusing it");
    }
    // Incompatible feature bit 2: an external data file.
    if version >= 3 && (h.len() < 80 || be64(72) & 0b100 != 0) {
        bail!("the downloaded disk uses an external data file; refusing it");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn images_of_the_two_processor_types_have_their_own_tags() {
        assert_eq!(tag(Arch::Arm64, "ubuntu-24.04"), "ubuntu-24.04");
        assert_eq!(tag(Arch::X86_64, "ubuntu-24.04"), "amd64-ubuntu-24.04");
    }

    #[test]
    fn parts_join_in_order_across_block_boundaries() {
        let dir = std::env::temp_dir().join(format!("agentpc-join-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sizes = [WRITE_BLOCK + 7, 1, 2 * WRITE_BLOCK, 0, 3];
        let mut want = Vec::new();
        let parts: Vec<PathBuf> = (0u8..)
            .zip(sizes)
            .map(|(i, n)| {
                let p = dir.join(format!("part-{i}"));
                std::fs::write(&p, vec![i + 1; n]).unwrap();
                want.extend(vec![i + 1; n]);
                p
            })
            .collect();
        join_parts(&parts, &dir.join("out")).unwrap();
        assert!(std::fs::read(dir.join("out")).unwrap() == want);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dated_tags_are_write_once_and_checks_fail_closed() {
        let tag = "ubuntu-24.04-20261003";
        assert!(dated_tag_available(br#"{"tags":[]}"#, tag).unwrap());
        assert!(dated_tag_available(br#"{"tags":["ubuntu","ubuntu-24.04"]}"#, tag).unwrap());
        assert!(!dated_tag_available(br#"{"tags":["ubuntu-24.04-20261003"]}"#, tag).unwrap());
        for output in [
            &b"not JSON"[..],
            &b"{}"[..],
            &b"{\"tags\":null}"[..],
            &b"{\"tags\":[42]}"[..],
            &b"{\"tags\":[\"ubuntu-24.04-20261003\",42]}"[..],
        ] {
            assert!(dated_tag_available(output, tag).is_err());
        }
    }

    #[test]
    fn dated_publication_preserves_existing_tags_and_uses_uploaded_digest() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("agentpc-tags-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let tag = "ubuntu-24.04-20261003";
        let digest = "a".repeat(64);
        // Network/auth failures and malformed responses must never reach `oras tag`.
        for (case, output, exit, want) in [
            ("new", r#"{"tags":[]}"#, 0, Some(true)),
            (
                "existing",
                r#"{"tags":["ubuntu-24.04-20261003"]}"#,
                0,
                Some(false),
            ),
            ("network", "", 1, None),
            ("malformed", "{}", 0, None),
        ] {
            let dir = root.join(case);
            std::fs::create_dir_all(&dir).unwrap();
            let fake = dir.join("oras");
            std::fs::write(&fake, format!(
                "#!/bin/sh\nif [ \"$1\" = repo ]; then\n  printf '%s' '{output}'\n  exit {exit}\nfi\nprintf '%s\\n' \"$@\" > \"$(dirname \"$0\")/called\"\n"
            )).unwrap();
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();
            let result = publish_dated_tag(&fake, "localhost:5000/test", tag, &digest, true);
            match want {
                Some(want) => assert_eq!(result.unwrap(), want),
                None => assert!(result.is_err()),
            }
            let called = dir.join("called");
            if want == Some(true) {
                assert_eq!(
                    std::fs::read_to_string(called).unwrap(),
                    format!("tag\nlocalhost:5000/test@sha256:{digest}\n{tag}\n--plain-http\n")
                );
            } else {
                assert!(!called.exists(), "{case} must not write a dated tag");
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A registry on this computer that gives each connection the next of `replies` (status and
    /// headers, then the body) and closes it. Returns the requests' first lines and ranges.
    fn fake_registry(
        replies: Vec<(String, Vec<u8>)>,
    ) -> (Registry, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{BufRead, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let registry = Registry {
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
            base: format!("http://{}/v2/o/image", listener.local_addr().unwrap()),
            repo: "o/image".into(),
            token: tokio::sync::Mutex::new(None),
            pause: std::time::Duration::ZERO,
            stall: std::time::Duration::from_secs(60),
        };
        let server = std::thread::spawn(move || {
            let mut asked = vec![];
            for (head, body) in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let lines = std::io::BufReader::new(&stream).lines();
                let lines: Vec<String> = lines
                    .map(|l| l.unwrap().to_ascii_lowercase())
                    .take_while(|l| !l.is_empty())
                    .collect();
                let field = |name: &str| lines.iter().find(|l| l.starts_with(name)).cloned();
                asked.push(
                    [field("get "), field("range:"), field("authorization:")]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join("|"),
                );
                write!(stream, "HTTP/1.1 {head}\r\nConnection: close\r\n\r\n").unwrap();
                stream.write_all(&body).unwrap();
            }
            asked
        });
        (registry, server)
    }

    fn test_blob(content: &[u8]) -> Blob {
        let digest = Sha256::digest(content);
        let sha256: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        Blob {
            title: "disk.qcow2.part-aaa".into(),
            digest: format!("sha256:{sha256}"),
            sha256,
            size: content.len() as u64,
        }
    }

    #[test]
    fn a_part_continues_where_it_stopped_and_is_only_kept_when_verified() {
        let root = std::env::temp_dir().join(format!("agentpc-part-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let blob = test_blob(b"abcdef");
        let (dest, part) = (root.join(&blob.title), root.join(blob.partial()));
        let whole = |body: &[u8]| {
            (
                format!("200 OK\r\nContent-Length: {}", body.len()),
                body.to_vec(),
            )
        };
        let cut = |body: &[u8]| ("200 OK\r\nContent-Length: 6".to_string(), body.to_vec());
        let rest = |from: usize, body: &[u8]| {
            (
                format!(
                    "206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {from}-5/6",
                    body.len()
                ),
                body.to_vec(),
            )
        };
        let no = |status: &str| (format!("{status}\r\nContent-Length: 0"), vec![]);
        // What an earlier download left, the replies, the ranges asked for, whether it works.
        type Case<'a> = (&'a [u8], Vec<(String, Vec<u8>)>, &'a [&'a str], bool);
        let cases: Vec<Case> = vec![
            (b"", vec![whole(b"abcdef")], &[""], true),
            // A dropped connection, twice.
            (
                b"",
                vec![cut(b"ab"), rest(2, b"cd"), rest(4, b"ef")],
                &["", "2-", "4-"],
                true,
            ),
            // An earlier download's part: continued, whole, too long, or damaged.
            (b"abc", vec![rest(3, b"def")], &["3-"], true),
            (b"abcdef", vec![], &[], true),
            (b"abcdefgh", vec![whole(b"abcdef")], &[""], true),
            (
                b"xyz",
                vec![rest(3, b"def"), whole(b"abcdef")],
                &["3-", ""],
                true,
            ),
            // A server that doesn't do ranges sends it all again.
            (b"abc", vec![whole(b"abcdef")], &["3-"], true),
            // A busy one is asked again, one that says no isn't.
            (b"", vec![no("503 Busy"), whole(b"abcdef")], &["", ""], true),
            (b"", vec![no("404 Not Found")], &[""], false),
            // Wrong content, more than was declared, another range than asked for.
            (b"", vec![whole(b"abcdeX")], &[""], false),
            (b"", vec![whole(b"abcdefg")], &[""], false),
            (b"abc", vec![rest(2, b"cdef")], &["3-"], false),
            // Never the whole of it.
            (b"", vec![cut(b""); 5], &["", "", "", "", ""], false),
            (
                b"",
                [vec![cut(b"ab")], vec![rest(2, b""); 4]].concat(),
                &["", "2-", "2-", "2-", "2-"],
                false,
            ),
        ];
        let runtime = tokio::runtime::Runtime::new().unwrap();
        for (i, (left, replies, ranges, works)) in cases.into_iter().enumerate() {
            let _ = std::fs::remove_file(&dest);
            std::fs::write(&part, left).unwrap();
            let (registry, server) = fake_registry(replies);
            let done = AtomicU64::new(partial_len(&part, blob.size));
            let got = runtime.block_on(fetch_blob(&registry, &blob, &root, &done, 6));
            assert_eq!(got.is_ok(), works, "case {i}: {got:?}");
            let asked = server.join().unwrap();
            let asked: Vec<&str> = asked
                .iter()
                .map(|a| a.split_once("|range: bytes=").map_or("", |(_, r)| r))
                .collect();
            assert_eq!(asked, ranges, "case {i}");
            assert_eq!(dest.exists(), works, "case {i}");
            if works {
                assert_eq!(std::fs::read(&dest).unwrap(), b"abcdef", "case {i}");
                assert!(!part.exists(), "case {i}");
                assert_eq!(done.into_inner(), 6, "case {i}");
            }
        }
        // The next pull goes on from what the last case got.
        assert_eq!(std::fs::read(&part).unwrap(), b"ab");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_connection_that_stalls_is_made_again() {
        use std::io::{BufRead, Write};
        let root = std::env::temp_dir().join(format!("agentpc-stall-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (mut registry, idle) = fake_registry(vec![]);
        idle.join().unwrap();
        registry.base = format!("http://{}/v2/o/image", listener.local_addr().unwrap());
        registry.stall = std::time::Duration::from_millis(200);
        let server = std::thread::spawn(move || {
            // Before the first byte, for a while; in the middle; and then the rest.
            let mut held = vec![];
            let outage = [""; 5];
            for reply in outage.into_iter().chain([
                "HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc",
                "HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\n\r\ndef",
            ]) {
                let (mut stream, _) = listener.accept().unwrap();
                let lines = std::io::BufReader::new(&stream).lines();
                lines
                    .map(|l| l.unwrap())
                    .take_while(|l| !l.is_empty())
                    .count();
                stream.write_all(reply.as_bytes()).unwrap();
                held.push(stream);
            }
        });
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let done = AtomicU64::new(0);
        runtime
            .block_on(fetch_blob(
                &registry,
                &test_blob(b"abcdef"),
                &root,
                &done,
                6,
            ))
            .unwrap();
        server.join().unwrap();
        assert_eq!(
            std::fs::read(root.join("disk.qcow2.part-aaa")).unwrap(),
            b"abcdef"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_download_that_outlasts_its_token_gets_a_new_one() {
        let root = std::env::temp_dir().join(format!("agentpc-token-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let blob = test_blob(b"abc");
        let no = "401 Unauthorized\r\nContent-Length: 0";
        let (mut registry, server) = fake_registry(vec![
            (no.into(), vec![]),
            // Where to get one is asked for again, and this registry then wants none.
            ("200 OK\r\nContent-Length: 0".into(), vec![]),
            ("200 OK\r\nContent-Length: 3".into(), b"abc".to_vec()),
        ]);
        registry.token = tokio::sync::Mutex::new(Some("old".into()));
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let done = AtomicU64::new(0);
        runtime
            .block_on(fetch_blob(&registry, &blob, &root, &done, 3))
            .unwrap();
        let asked = server.join().unwrap();
        assert!(asked[0].ends_with("|authorization: bearer old"));
        assert!(asked[1].starts_with("get /v2/ "));
        assert!(!asked[2].contains("authorization"));
        std::fs::remove_dir_all(root).unwrap();
    }

    fn qcow2(version: u32, backing: u64, incompat: u64) -> Vec<u8> {
        let mut h = vec![0u8; 104];
        h[..4].copy_from_slice(b"QFI\xfb");
        h[4..8].copy_from_slice(&version.to_be_bytes());
        h[8..16].copy_from_slice(&backing.to_be_bytes());
        h[72..80].copy_from_slice(&incompat.to_be_bytes());
        h
    }

    #[test]
    fn downloaded_disks_must_stand_alone() {
        assert!(check_qcow2_header(&qcow2(3, 0, 0)).is_ok());
        assert!(check_qcow2_header(&qcow2(2, 0, 0)).is_ok());
        // A backing file, an external data file, another format or version, a short file.
        assert!(check_qcow2_header(&qcow2(3, 0x200, 0)).is_err());
        assert!(check_qcow2_header(&qcow2(3, 0, 0b100)).is_err());
        assert!(check_qcow2_header(&qcow2(4, 0, 0)).is_err());
        assert!(
            check_qcow2_header(
                b"\x7fELF and more bytes than the header needs, padding padding padding padding"
            )
            .is_err()
        );
        assert!(check_qcow2_header(&qcow2(3, 0, 0)[..40]).is_err());
        // Other incompatible bits (dirty, corrupt, compression type) are qemu's to judge.
        assert!(check_qcow2_header(&qcow2(3, 0, 0b1)).is_ok());
    }

    #[test]
    fn reads_manifest_layers() {
        let hex = "ab".repeat(32);
        let layer = |title: &str, digest: &str, size: u64| {
            serde_json::json!({
                "digest": digest,
                "size": size,
                "annotations": {"org.opencontainers.image.title": title}
            })
        };
        let b = Blob::of(&layer("disk.qcow2.part-aaa", &format!("sha256:{hex}"), 42)).unwrap();
        assert_eq!(b.title, "disk.qcow2.part-aaa");
        assert_eq!(b.sha256, hex);
        assert_eq!(b.size, 42);
        let ok = format!("sha256:{hex}");
        // Only the names a push makes: a path, a dotfile, or another layer's `.part` temp name
        // (which would let two downloads share a file) are refused.
        for title in [
            "../x",
            "",
            ".hidden",
            "disk.qcow2.part-aaa.part",
            "disk.qcow2.part-",
            "disk.qcow2.part-AA",
            "vars.fd.part",
            "notes.txt",
        ] {
            assert!(Blob::of(&layer(title, &ok, 1)).is_err(), "{title}");
        }
        // Digest and size must be well formed and in range.
        for (digest, size) in [
            ("md5:ab", 1),
            ("sha256:ab", 1),
            (&*format!("sha256:{}", "AB".repeat(32)), 1),
            (&*format!("sha256:{}", "zz".repeat(32)), 1),
            (&*ok, 0),
            (&*ok, MAX_LAYER + 1),
        ] {
            assert!(
                Blob::of(&layer("vars.fd", digest, size)).is_err(),
                "{digest} {size}"
            );
        }
        assert!(
            Blob::of(&serde_json::json!({
                "digest": ok,
                "annotations": {"org.opencontainers.image.title": "vars.fd"}
            }))
            .is_err()
        );
    }

    #[test]
    fn manifest_layers_are_unique_and_complete() {
        let ok = format!("sha256:{}", "ab".repeat(32));
        let layer = |title: &str| {
            serde_json::json!({
                "digest": ok,
                "size": 1,
                "annotations": {"org.opencontainers.image.title": title}
            })
        };
        assert!(Blob::all(&[layer("disk.qcow2.part-aaa"), layer("vars.fd")]).is_ok());
        for layers in [
            vec![
                layer("vars.fd"),
                layer("disk.qcow2.part-aaa"),
                layer("disk.qcow2.part-aaa"),
            ],
            vec![layer("vars.fd")],
            vec![layer("disk.qcow2.part-aaa")],
            vec![],
        ] {
            assert!(Blob::all(&layers).is_err());
        }
    }

    #[test]
    fn only_loopback_registries_use_plain_http() {
        for host in [
            "localhost",
            "localhost:5000",
            "LOCALHOST",
            "127.0.0.1",
            "127.0.0.1:5000",
            "127.1.2.3",
            "[::1]:5000",
        ] {
            assert!(plain_http(host), "{host}");
        }
        for host in [
            "ghcr.io",
            "localhost.example.com",
            "localhost.example.com:5000",
            "127.0.0.1.example.com",
            "127.0.0.1.nip.io:80",
            "10.0.0.1",
            "[2001:db8::1]:5000",
        ] {
            assert!(!plain_http(host), "{host}");
        }
    }

    #[test]
    fn config_blobs_are_bounded_and_checked() {
        use std::io::{Read, Write};
        let body = br#"{"version":"x"}"#;
        let sha: String = Sha256::digest(body)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        for (declared, digest, served, ok) in [
            (body.len() as u64, sha.clone(), &body[..], true),
            (body.len() as u64, "00".repeat(32), &body[..], false),
            (4, sha.clone(), &body[..], false),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/", listener.local_addr().unwrap());
            let served = served.to_vec();
            let server = std::thread::spawn(move || {
                let (mut s, _) = listener.accept().unwrap();
                let mut req = [0u8; 1024];
                let _ = s.read(&mut req);
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    served.len()
                );
                let _ = s.write_all(&served);
            });
            let d = Descriptor {
                digest: format!("sha256:{digest}"),
                sha256: digest,
                size: declared,
            };
            let got = runtime.block_on(fetch_bounded(http.get(url), &d));
            server.join().unwrap();
            assert_eq!(got.is_ok(), ok);
        }
    }

    #[test]
    fn structurally_broken_qcow2_fails_the_check_that_guards_replacement() {
        if crate::qemu::which("qemu-img").is_none() {
            return; // qemu-img is installed wherever images are pulled
        }
        // A header check_downloaded accepts, with an impossible cluster size.
        let mut h = vec![0u8; 104];
        h[..4].copy_from_slice(b"QFI\xfb");
        h[4..8].copy_from_slice(&3u32.to_be_bytes());
        assert!(check_qcow2_header(&h).is_ok());
        let p = std::env::temp_dir().join(format!("agentpc-broken-{}.qcow2", std::process::id()));
        std::fs::write(&p, &h).unwrap();
        let checked = run(
            "qemu-img",
            &["check", "-q", "-f", "qcow2", &p.to_string_lossy()],
        );
        std::fs::remove_file(&p).unwrap();
        assert!(checked.is_err());
    }

    #[test]
    fn hashes_files_for_resume() {
        let p = std::env::temp_dir().join(format!("agentpc-sha-test-{}", std::process::id()));
        std::fs::write(&p, b"abc").unwrap();
        assert_eq!(
            file_sha256(&p).as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        std::fs::remove_file(&p).unwrap();
        assert_eq!(file_sha256(&p), None);
    }
}
