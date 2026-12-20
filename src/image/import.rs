//! Import a disk image into a sealed golden — the way a cloud image, a VM
//! export or an ISO becomes something the node can clone.
//!
//! `POST /api/v1/volumes/import` starts a job; `GET …/import/{id}` follows
//! it. The source is a local file or a URL (streamed to
//! `<data_dir>/imports/`, never held in memory), the format is detected by
//! magic (`raw`, `qcow2`, `vmdk`, `ova`, `iso` is raw), only the clusters
//! the image actually carries are written, and the result is sealed with
//! its disk shape recorded (`gpt`/`mbr`/`iso9660`/`ext4`) so every clone can
//! be given its own identity. Thin from the first byte: a 2 GB cloud image
//! with 600 MB used costs 600 MB.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::drive::BlockDevice;
use crate::image::decode::{self, SourceFormat};
use crate::mgmt::AppState;
use crate::volume::{CreateOptions, RedundancyPolicy, VolumeId};

/// A server CA and a client identity, PEM (#383).
#[derive(Debug, Clone, Default)]
pub struct ClientTls {
    pub ca: Option<Vec<u8>>,
    pub cert: Vec<u8>,
    pub key: Vec<u8>,
}

/// The node CA (PEM) as an import trusts it (#750): the file's bytes when
/// they hold at least one certificate, else nothing, so a CA not there yet,
/// or not one, never fails an import that did not need it.
pub fn node_ca_pem(path: Option<&str>) -> Option<Vec<u8>> {
    let pem = std::fs::read(path?).ok()?;
    let certs = rustls_pemfile::certs(&mut std::io::Cursor::new(&pem)).filter_map(Result::ok).count();
    (certs > 0).then_some(pem)
}

/// The client an import fetches with: the built-in roots, the node CA (the
/// node's own registry and peers sign with it, #750), and a caller's own
/// CA and identity (#383).
fn client_for(spec: &ImportSpec, timeout: std::time::Duration) -> Result<crate::http::Client, String> {
    let mut b = crate::http::Client::builder().timeout(timeout);
    if let Some(ca) = &spec.node_ca {
        b = b.add_root_certificate_pem(ca.clone());
    }
    if let Some(t) = &spec.tls {
        if let Some(ca) = &t.ca {
            b = b.add_root_certificate_pem(ca.clone());
        }
        b = b.identity_pem(t.cert.clone(), t.key.clone());
    }
    b.build().map_err(|e| e.to_string())
}

#[derive(Debug, Clone, Deserialize)]
pub struct ImportSpec {
    /// Name of the golden volume.
    pub name: String,
    /// A local file…
    #[serde(default)]
    pub file: Option<String>,
    /// …or a URL to stream first…
    #[serde(default)]
    pub url: Option<String>,
    /// …or a blob in the engine's blob store, `sha256:<hex>` (#733), read
    /// in place: nothing staged, the blob held until the import ends.
    #[serde(default)]
    pub blob: Option<String>,
    /// The blob, held: resolved by the caller before [`Imports::start`] so
    /// a digest not held is refused there (`404`), never a failed job.
    #[serde(skip)]
    pub blob_source: Option<crate::blobs::source::BlobSource>,
    /// …or a sealed volume in this engine, by id (#737), read in place as a
    /// blob is: the registry's raw blob volumes. Never written; held against
    /// a delete until the import ends.
    #[serde(default)]
    pub volume: Option<String>,
    /// How many bytes of `volume` are the image (absent: all of it).
    #[serde(default)]
    pub byte_len: Option<u64>,
    /// The volume, held: resolved by the caller before [`Imports::start`],
    /// so one missing or not sealed is refused there, never a failed job.
    #[serde(skip)]
    pub volume_source: Option<crate::volume::source::VolumeSource>,
    /// `raw`, `qcow2`, `vmdk`, `ova`; absent = detect by magic.
    #[serde(default)]
    pub format: Option<String>,
    /// Redundancy for the golden (and so for its clones).
    #[serde(default)]
    pub redundancy: Option<String>,
    /// Grow the volume beyond the image's size (never shrink).
    #[serde(default)]
    pub size: Option<String>,
    /// Which half of the node's storage the golden lands in: `system` (the
    /// goldens an image build replaces) or `data` (identity and state).
    ///
    /// Absent means the node decides — system where it has a system slab,
    /// otherwise data. Without this a registry box, whose drives are all
    /// `role=data`, asked for a system slab that does not exist and failed
    /// the import on its first write (#93).
    #[serde(default)]
    pub role: Option<String>,
    /// Seal when done (default true). `false` leaves it writable.
    #[serde(default = "yes")]
    pub seal: bool,
    /// The content's sha256 (every byte of its virtual size), as a node's
    /// `POST /api/v1/goldens` reported it (#143): the import fails (`verify`)
    /// when what arrived is not that content, and is recorded as a golden.
    #[serde(default)]
    pub sha256: Option<String>,
    /// The golden it was made from, by name, for the record (#143).
    #[serde(default)]
    pub parent: Option<String>,
    /// What its builder said about it, for the record (#143).
    #[serde(default)]
    pub provenance: std::collections::BTreeMap<String, String>,
    /// Keep a downloaded file after the import.
    #[serde(default)]
    pub keep_download: bool,
    /// Read every filesystem the image carries (the volume itself, or each
    /// GPT partition — XFS and ext2/3/4) end to end before sealing, and fail
    /// the import if one that was recognised does not read (#147). Default
    /// true; `false` still finds and reports them, without walking.
    #[serde(default = "yes")]
    pub verify: bool,
    /// How the URL is fetched over TLS (#383): the server's CA and a client
    /// certificate to present. Set by the engine (a node pulling from forge
    /// with its enrolled certificate), never by a request.
    #[serde(skip)]
    pub tls: Option<ClientTls>,
    /// The node CA, PEM (#750): `[management] tls_client_ca`, read by
    /// [`Imports::start`], trusted beside the built-in roots. Set by the
    /// engine, never by a request.
    #[serde(skip)]
    pub node_ca: Option<Vec<u8>>,
    /// Labels kept with who made it (#422): `storm.io/test-run`.
    #[serde(default)]
    pub labels: std::collections::BTreeMap<String, String>,
    /// Who asked, recorded as the volume's creator (#422). Set by the engine.
    #[serde(skip)]
    pub creator: Option<String>,
    /// The golden's namespace (#408): `stormcos` when absent. A name is
    /// unique within a namespace other than the default, and the
    /// namespace's quota is kept.
    #[serde(default)]
    pub namespace: Option<String>,
    /// The logical block the golden and its clones are presented at: 512 or
    /// 4096 (#110). Absent means what the image was authored for: a GPT at
    /// the LBA its header is at, an MBR disk or an ISO 9660 image at 512,
    /// anything else 4096. Linux reads a disk image's partitions, and
    /// `isofs` an ISO, only at the size they were laid in.
    #[serde(default)]
    pub lba: Option<u32>,
}

/// The logical block an imported image is presented at (#110): what it
/// asked for, else what its shape was authored for.
pub fn media_lba(asked: Option<u32>, fs: Option<&crate::volume::FsInfo>) -> u32 {
    if let Some(bs) = asked {
        return bs;
    }
    match fs.map(|f| f.kind.as_str()) {
        Some("gpt") => match fs.and_then(|f| f.features.as_deref()) {
            Some("lba=4096") => crate::volume::Lba::DEFAULT,
            _ => crate::volume::Lba::BOOT,
        },
        Some("mbr") | Some("iso9660") => crate::volume::Lba::BOOT,
        _ => crate::volume::Lba::DEFAULT,
    }
}

/// Present the imported volume at `media_lba`, its size a whole number of
/// those blocks so nothing at its tail is unaddressable (#110: an export
/// rounded a 3,375,104-byte namespace out of a 3,377,152-byte ISO's volume).
async fn settle_lba(
    state: &Arc<AppState>,
    spec: &ImportSpec,
    st: &Arc<RwLock<ImportStatus>>,
    vol_id: VolumeId,
    fs: Option<&crate::volume::FsInfo>,
) -> Result<(), String> {
    let bs = media_lba(spec.lba, fs);
    let mut vm = state.volume_manager.lock().await;
    let size = vm.get_volume(&vol_id).map(|h| h.capacity_bytes()).ok_or("volume vanished")?;
    let whole = size.div_ceil(bs as u64) * bs as u64;
    if whole != size {
        vm.resize_volume(vol_id, whole).await.map_err(|e| format!("rounding the size up to {bs}-byte blocks: {e}"))?;
    }
    if vm.lba(&vol_id) != Some(bs) {
        vm.set_lba(vol_id, bs).await.map_err(|e| format!("lba: {e}"))?;
    }
    drop(vm);
    st.write().await.lba = Some(bs);
    Ok(())
}

fn yes() -> bool {
    true
}

/// A filesystem the image carries that was recognised and does not read is
/// an image nothing will boot: fail rather than seal it, unless the caller
/// asked not to verify.
pub(crate) fn verdict(spec: &ImportSpec, found: &[crate::fs::survey::FoundFs]) -> Result<(), String> {
    if !spec.verify {
        return Ok(());
    }
    let bad: Vec<String> = found
        .iter()
        .filter_map(|f| {
            f.error.as_ref().map(|e| match f.partition {
                Some(p) => format!("partition {p} ({}): {e}", f.kind),
                None => format!("{}: {e}", f.kind),
            })
        })
        .collect();
    if bad.is_empty() {
        Ok(())
    } else {
        Err(format!("the image does not read cleanly ({}); import with \"verify\": false to keep it anyway", bad.join("; ")))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportState {
    Downloading,
    Writing,
    Sealing,
    Done,
    Failed,
}

/// Which part of an import failed (#125), so a caller need not guess from
/// the message whether the source or the engine broke.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Getting the bytes: the URL, the server, the connection, after every
    /// retry and resume the transfer allows.
    Fetch,
    /// The engine storing them: the volume, its writes, the staging file, the
    /// seal.
    Write,
    /// What the bytes are: an image that does not decode, is empty, or holds
    /// a filesystem that does not read (#147, #198).
    Verify,
}

/// A failed import: the phase and the error.
#[derive(Debug, Clone)]
pub struct Fail {
    pub phase: Phase,
    pub error: String,
}

impl Fail {
    fn new(phase: Phase, error: impl std::fmt::Display) -> Fail {
        Fail { phase, error: error.to_string() }
    }
    /// An HTTP error: the source's, unless the receiving side failed.
    fn http(e: crate::http::Error) -> Fail {
        Fail::new(if e.is_local() { Phase::Write } else { Phase::Fetch }, e)
    }
}

/// Anything not said otherwise is the engine's.
impl From<String> for Fail {
    fn from(error: String) -> Fail {
        Fail { phase: Phase::Write, error }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportStatus {
    pub id: Uuid,
    pub name: String,
    pub state: ImportState,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    pub virtual_size: u64,
    /// Bytes of the image walked so far (of `virtual_size`).
    pub progress_bytes: u64,
    /// Bytes actually written to the volume (what the golden costs).
    pub written_bytes: u64,
    pub downloaded_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fs: Option<serde_json::Value>,
    /// The logical block the golden is presented at (#110), once known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lba: Option<u32>,
    /// The filesystems found inside it — the root, `/boot`, and so on — with
    /// what reading each found (#147).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub filesystems: Vec<crate::fs::survey::FoundFs>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// On a failure, which part failed (#125): `fetch`, `write` or `verify`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<Phase>,
    pub started_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<u64>,
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[derive(Default)]
pub struct Imports {
    jobs: HashMap<Uuid, Arc<RwLock<ImportStatus>>>,
}

impl Imports {
    pub async fn status(&self, id: &Uuid) -> Option<ImportStatus> {
        match self.jobs.get(id) {
            Some(j) => Some(j.read().await.clone()),
            None => None,
        }
    }

    pub async fn all(&self) -> Vec<ImportStatus> {
        let mut out = Vec::new();
        for j in self.jobs.values() {
            out.push(j.read().await.clone());
        }
        out.sort_by_key(|s| s.started_at);
        out
    }

    /// Start an import. Validation that can fail fast happens here; the
    /// long part runs behind the returned status.
    pub fn start(&mut self, state: Arc<AppState>, mut spec: ImportSpec) -> Result<Arc<RwLock<ImportStatus>>, String> {
        if spec.node_ca.is_none() {
            spec.node_ca = node_ca_pem(state.config.management.tls_client_ca.as_deref());
        }
        if spec.name.trim().is_empty() {
            return Err("name must not be empty".into());
        }
        if let Some(ns) = &spec.namespace {
            if !crate::volume::metadata::valid_namespace(ns) {
                return Err(format!("'{ns}' is not a namespace name (a DNS-1123 label)"));
            }
        }
        let source = match (&spec.file, &spec.url, &spec.blob, &spec.volume) {
            (Some(f), None, None, None) => f.clone(),
            (None, Some(u), None, None) => u.clone(),
            (None, None, Some(_), None) => match &spec.blob_source {
                Some(b) => b.name(),
                None => return Err("the blob was not looked up before the import started".into()),
            },
            (None, None, None, Some(_)) => match &spec.volume_source {
                Some(v) => v.describe(),
                None => return Err("the volume was not looked up before the import started".into()),
            },
            (None, None, None, None) => return Err("give file, url, blob or volume".into()),
            _ => return Err("give one of file, url, blob or volume".into()),
        };
        if spec.byte_len.is_some() && spec.volume.is_none() {
            return Err("byte_len is the length of a `volume` source; give it with one".into());
        }
        if let Some(r) = &spec.redundancy {
            RedundancyPolicy::parse(r).map_err(|e| format!("redundancy: {e}"))?;
        }
        if let Some(r) = &spec.role {
            crate::drive::slab::SlabRole::parse(r)
                .ok_or_else(|| format!("invalid role '{r}' (use system or data)"))?;
        }
        if let Some(bs) = spec.lba {
            if bs != crate::volume::Lba::BOOT && bs != crate::volume::Lba::DEFAULT {
                return Err(format!("lba {bs}: a volume is presented at 512 or 4096 bytes per block"));
            }
        }
        if let Some(f) = &spec.format {
            match f.to_ascii_lowercase().as_str() {
                "raw" | "qcow2" | "vmdk" | "ova" | "iso" => {}
                other => return Err(format!("format {other:?}: raw, qcow2, vmdk, ova or iso")),
            }
        }
        let id = Uuid::new_v4();
        let status = Arc::new(RwLock::new(ImportStatus {
            id,
            name: spec.name.clone(),
            state: if spec.url.is_some() { ImportState::Downloading } else { ImportState::Writing },
            source,
            format: spec.format.clone(),
            virtual_size: 0,
            progress_bytes: 0,
            written_bytes: 0,
            downloaded_bytes: 0,
            volume_id: None,
            fs: None,
            lba: None,
            filesystems: Vec::new(),
            error: None,
            phase: None,
            started_at: now(),
            finished_at: None,
        }));
        let st = status.clone();
        tokio::spawn(async move {
            // Its creates, seal and deletes owe their persist, made once the
            // import has let go of the volume manager (#364, #415: a plain
            // spawn persisted under it, across the device flushes). Done is
            // said only after that persist, so a caller that sees it sees a
            // record that is written.
            let vm = state.volume_manager.clone();
            let publish_state = state.clone();
            let work = {
                let (state, st) = (state.clone(), st.clone());
                crate::lockwatch::spawn_owing(async move { run(&state, &spec, &st).await }, move || async move {
                    if let Err(e) = crate::volume::VolumeManager::persist_detached_checked(&vm).await {
                        tracing::error!("import: its changes were not written to the volume metadata: {e}");
                    }
                    crate::mgmt::api::volumes::request_read_table_publish(publish_state).await;
                })
            };
            let outcome = match work.await {
                Ok(o) => o,
                Err(e) => Err(Fail::new(Phase::Write, format!("the import task: {e}"))),
            };
            let mut s = st.write().await;
            s.finished_at = Some(now());
            match outcome {
                Ok(()) => s.state = ImportState::Done,
                Err(e) => {
                    s.state = ImportState::Failed;
                    s.error = Some(e.error);
                    s.phase = Some(e.phase);
                }
            }
        });
        self.jobs.insert(id, status.clone());
        Ok(status)
    }
}

/// A readable image of any supported shape.
pub enum Source {
    Raw { input: decode::Input, len: u64 },
    Qcow2(decode::qcow2::Qcow2),
    Vmdk(decode::vmdk::Vmdk),
}

impl Source {
    pub fn virtual_size(&self) -> u64 {
        match self {
            Source::Raw { len, .. } => *len,
            Source::Qcow2(q) => q.virtual_size(),
            Source::Vmdk(v) => v.virtual_size(),
        }
    }

    /// The natural copy unit: the format's own allocation unit, so a hole
    /// next to data is never written as zeros.
    pub fn chunk(&self) -> u64 {
        match self {
            Source::Raw { .. } => 1 << 20,
            Source::Qcow2(q) => q.cluster_size,
            Source::Vmdk(v) => v.chunk,
        }
    }

    /// Whether `[off, off+chunk)` may carry data. `false` is definite.
    pub async fn may_have_data(&mut self, off: u64, chunk: u64) -> Result<bool, String> {
        match self {
            Source::Raw { .. } => Ok(true),
            Source::Qcow2(q) => {
                let first = off / q.cluster_size;
                let last = (off + chunk - 1) / q.cluster_size;
                for c in first..=last {
                    if q.cluster_state(c).await.map_err(|e| e.to_string())? == decode::qcow2::ClusterState::Data {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Source::Vmdk(v) => {
                let mut o = off;
                while o < off + chunk {
                    if v.chunk_state(o).await.map_err(|e| e.to_string())? == decode::vmdk::GrainState::Data {
                        return Ok(true);
                    }
                    o += v.chunk;
                }
                Ok(false)
            }
        }
    }

    pub async fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<(), String> {
        match self {
            Source::Raw { input, .. } => {
                let got = input.read_at(off, buf).await.map_err(|e| e.to_string())?;
                buf[got..].fill(0);
                Ok(())
            }
            Source::Qcow2(q) => q.read_at(off, buf).await.map_err(|e| e.to_string()),
            Source::Vmdk(v) => v.read_at(off, buf).await.map_err(|e| e.to_string()),
        }
    }
}

/// Open a file as whatever it is.
pub async fn open_source(path: &Path, forced: Option<&str>) -> Result<(Source, SourceFormat), String> {
    let input = decode::Input::file(path).await.map_err(|e| format!("{}: {e}", path.display()))?;
    open_input(input, forced, Some(path)).await.map_err(|e| format!("{}: {e}", path.display()))
}

/// Where the bytes of an import are.
enum Origin<'a> {
    Path(&'a Path),
    Blob(&'a crate::blobs::source::BlobSource),
    Volume(&'a crate::volume::source::VolumeSource),
}

/// Open a file or a blob (#733) as whatever it is. `path` is the file's,
/// where a VMDK descriptor's extent files are found; a blob has none, and a
/// descriptor VMDK from one is refused.
pub async fn open_input(
    mut input: decode::Input,
    forced: Option<&str>,
    path: Option<&Path>,
) -> Result<(Source, SourceFormat), String> {
    let detected = decode::detect_input(&mut input).await.map_err(|e| e.to_string())?;
    let format = match forced.map(|f| f.to_ascii_lowercase()) {
        Some(f) => match f.as_str() {
            "raw" | "iso" => SourceFormat::Raw,
            "qcow2" => SourceFormat::Qcow2,
            "vmdk" => SourceFormat::Vmdk,
            "ova" => SourceFormat::Ova,
            _ => detected,
        },
        None => detected,
    };
    let src = match format {
        SourceFormat::Raw => {
            let len = input.len();
            Source::Raw { input, len }
        }
        SourceFormat::Qcow2 => Source::Qcow2(decode::qcow2::Qcow2::from_input(input).await.map_err(|e| e.to_string())?),
        SourceFormat::Vmdk => Source::Vmdk(match path {
            Some(p) => decode::vmdk::Vmdk::open(p).await,
            None => decode::vmdk::Vmdk::from_input(input).await,
        }
        .map_err(|e| e.to_string())?),
        SourceFormat::Ova => {
            let (win, name) = decode::ova::vmdk_window_in(input)
                .await
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "no .vmdk member in the OVA".to_string())?;
            tracing::info!(member = %name, "importing the VMDK inside the OVA");
            Source::Vmdk(decode::vmdk::Vmdk::from_window(win).await.map_err(|e| e.to_string())?)
        }
        SourceFormat::Unsupported(n) => return Err(format!("{n} images are not supported; convert with qemu-img convert -O qcow2")),
    };
    Ok((src, format))
}

async fn run(state: &Arc<AppState>, spec: &ImportSpec, st: &Arc<RwLock<ImportStatus>>) -> Result<(), Fail> {
    // A raw image over HTTP is written as it arrives, with nothing staged.
    //
    // Raw is sequential, so there is no reason to spool it — and spooling
    // means needing room for the image's *whole virtual size* on a node about
    // to store only the parts that are used. A 32 GB image with 9 GB in it
    // failed with ENOSPC while the volume it was headed for had room three
    // times over. qcow2 and VMDK still stage: their decoders seek.
    if let (Some(url), Some("raw" | "iso" | "iso9660")) = (&spec.url, spec.format.as_deref()) {
        return stream_raw(state, spec, st, url).await;
    }

    // A blob is read where it is, held until the import ends (#733).
    if let Some(b) = &spec.blob_source {
        return write_and_seal(state, spec, st, Origin::Blob(b)).await;
    }
    // A sealed volume likewise (#737).
    if let Some(v) = &spec.volume_source {
        return write_and_seal(state, spec, st, Origin::Volume(v)).await;
    }

    // 1. Fetch, if a URL.
    let mut downloaded: Option<PathBuf> = None;
    let path: PathBuf = match (&spec.file, &spec.url) {
        (Some(f), _) => PathBuf::from(f),
        (None, Some(url)) => {
            let dir = state
                .data_dir
                .clone()
                .unwrap_or_else(std::env::temp_dir)
                .join("imports");
            tokio::fs::create_dir_all(&dir).await.map_err(|e| e.to_string())?;
            let target = dir.join(format!("{}.img", st.read().await.id.simple()));
            // An idle bound, per frame and to the headers (#359): the download
            // itself may take hours, a server that stops sending may not. It
            // resumes on failure and removes its partial file when it gives up.
            let client = client_for(spec, std::time::Duration::from_secs(120))?;
            let n = client.get_to_file(url, &target).await.map_err(Fail::http)?;
            {
                let mut s = st.write().await;
                s.downloaded_bytes = n;
                s.state = ImportState::Writing;
            }
            downloaded = Some(target.clone());
            target
        }
        _ => unreachable!("validated at start"),
    };

    let result = write_and_seal(state, spec, st, Origin::Path(&path)).await;
    if let Some(p) = downloaded {
        if !spec.keep_download {
            let _ = tokio::fs::remove_file(&p).await;
        }
    }
    result
}

/// Import a raw image straight off the wire.
///
/// The volume has to exist before the last byte arrives, so its size comes
/// from the request or from `Content-Length`. Only non-zero chunks are
/// written, exactly as the staged path does — a sparse image costs what it
/// uses, not what it spans.
async fn stream_raw(
    state: &Arc<AppState>,
    spec: &ImportSpec,
    st: &Arc<RwLock<ImportStatus>>,
    url: &str,
) -> Result<(), Fail> {
    let client = client_for(spec, std::time::Duration::from_secs(6 * 3600))?;
    let declared = match &spec.size {
        Some(s) => Some(crate::mgmt::config::parse_size(s).map_err(|e| format!("size: {e}"))?),
        None => None,
    };
    let length = client.content_length(url).await.map_err(Fail::http)?;
    let size = match (declared, length) {
        (Some(d), Some(l)) => d.max(l),
        (Some(d), None) => d,
        (None, Some(l)) => l,
        // Neither: a volume cannot be created without a size, and guessing one
        // would silently truncate the image.
        (None, None) => {
            return Err(Fail::new(
                Phase::Fetch,
                format!("{url} does not say how big it is (no Content-Length); give `size`"),
            ))
        }
    };
    {
        let mut s = st.write().await;
        s.format = Some("raw".into());
        s.virtual_size = size;
        s.state = ImportState::Writing;
    }

    let policy = match &spec.redundancy {
        Some(r) => RedundancyPolicy::parse(r)?,
        None => RedundancyPolicy::none(),
    };
    let role = spec.role.as_deref().and_then(crate::drive::slab::SlabRole::parse);
    let vol_id: VolumeId = {
        let mut vm = state.volume_manager.lock().await;
        vm.create_volume_with(&spec.name, size, CreateOptions::redundant(policy).in_role_opt(role))
            .await
            .map_err(|e| format!("create volume: {e}"))?
    };
    if let Err(r) = crate::mgmt::namespaces::settle(state, vol_id, spec.namespace.as_deref()).await {
        return Err(Fail::new(Phase::Write, r.message));
    }
    st.write().await.volume_id = Some(vol_id.0);
    if let Some(who) = &spec.creator {
        state.creators.lock().unwrap_or_else(|e| e.into_inner()).set(
            crate::mgmt::creators::volume(&vol_id.0),
            crate::mgmt::creators::Creator::new(who.clone(), spec.labels.clone()),
        );
    }
    let dev: Arc<dyn BlockDevice> = state
        .volume_manager
        .lock()
        .await
        .get_volume(&vol_id)
        .ok_or_else(|| "volume vanished after create".to_string())?;

    // The body arrives in frames of whatever size the server chose, and a
    // volume write wants a decent-sized piece — so frames are gathered into a
    // 4 MiB window and each window is written only if it holds something.
    const WINDOW: usize = 4 << 20;
    let (tx, mut rx) = tokio::sync::mpsc::channel::<bytes::Bytes>(8);
    let fetch = {
        let url = url.to_string();
        tokio::spawn(async move { client.get_to_channel(&url, tx).await })
    };

    let mut window: Vec<u8> = Vec::with_capacity(WINDOW);
    let mut off = 0u64;
    let mut written = 0u64;
    let outcome: Result<(), Fail> = async {
        while let Some(data) = rx.recv().await {
            let mut rest = &data[..];
            while !rest.is_empty() {
                let take = (WINDOW - window.len()).min(rest.len());
                window.extend_from_slice(&rest[..take]);
                rest = &rest[take..];
                if window.len() == WINDOW {
                    if window.iter().any(|&b| b != 0) {
                        dev.write(off, &window)
                            .await
                            .map_err(|e| format!("write at {off}: {e}"))?;
                        written += window.len() as u64;
                    }
                    off += window.len() as u64;
                    window.clear();
                    let mut s = st.write().await;
                    s.downloaded_bytes = off;
                    s.progress_bytes = off;
                    s.written_bytes = written;
                }
            }
        }
        if !window.is_empty() {
            if window.iter().any(|&b| b != 0) {
                dev.write(off, &window).await.map_err(|e| format!("write at {off}: {e}"))?;
                written += window.len() as u64;
            }
            off += window.len() as u64;
        }
        // The fetch's own error is the interesting one when both fail: a write
        // that stopped because the body did should not be reported as a disk
        // problem.
        match fetch.await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => return Err(Fail::http(e)),
            Err(e) => return Err(Fail::new(Phase::Write, format!("fetch task: {e}"))),
        }
        dev.flush().await.map_err(|e| e.to_string())?;
        Ok(())
    }
    .await;
    if let Err(e) = outcome {
        // Nothing half-imported survives as a volume.
        drop(dev);
        let _ = state.volume_manager.lock().await.delete_volume(vol_id).await;
        st.write().await.volume_id = None;
        return Err(e);
    }
    {
        let mut s = st.write().await;
        s.downloaded_bytes = off;
        s.progress_bytes = off;
        s.written_bytes = written;
        s.state = ImportState::Sealing;
    }

    let fs = crate::fs::disk::probe(&dev).await;
    let found = crate::fs::survey::survey(&dev, spec.verify).await;
    drop(dev);
    {
        let mut s = st.write().await;
        s.fs = fs.as_ref().map(|f| f.json());
        s.filesystems = found.clone();
    }
    if let Err(e) = verdict(spec, &found) {
        let _ = state.volume_manager.lock().await.delete_volume(vol_id).await;
        st.write().await.volume_id = None;
        return Err(Fail::new(Phase::Verify, e));
    }
    if let Err(e) = settle_lba(state, spec, st, vol_id, fs.as_ref()).await {
        let _ = state.volume_manager.lock().await.delete_volume(vol_id).await;
        st.write().await.volume_id = None;
        return Err(e.into());
    }
    let digest = match check_digest(state, spec, vol_id).await {
        Ok(d) => d,
        Err(e) => {
            let _ = state.volume_manager.lock().await.delete_volume(vol_id).await;
            st.write().await.volume_id = None;
            return Err(e);
        }
    };
    if spec.seal {
        crate::volume::VolumeManager::seal_volume_detached(&state.volume_manager, vol_id, fs)
            .await.map_err(|e| format!("seal: {e}"))?;
    } else if fs.is_some() {
        state.volume_manager.lock().await.set_fs_info(vol_id, fs).await.map_err(|e| e.to_string())?;
    }
    record_golden(state, spec, vol_id, digest).await;
    Ok(())
}

/// With `sha256` given (#143): the imported volume's digest, refused as a
/// `verify` failure when it is not the content the node made.
async fn check_digest(state: &Arc<AppState>, spec: &ImportSpec, vol_id: VolumeId) -> Result<Option<String>, Fail> {
    let Some(want) = spec.sha256.as_deref() else { return Ok(None) };
    let Some(dev) = state.volume_manager.lock().await.get_volume(&vol_id) else {
        return Err(Fail::new(Phase::Write, "the imported volume vanished"));
    };
    let got = crate::mgmt::goldens::digest(dev).await.map_err(|e| Fail::new(Phase::Write, e))?;
    if !got.eq_ignore_ascii_case(want.trim()) {
        return Err(Fail::new(
            Phase::Verify,
            format!("the content's sha256 is {got}, not the {want} it was imported as"),
        ));
    }
    Ok(Some(got))
}

/// An import that names its digest or provenance is a golden pulled from a
/// node (#143): kept in this node's goldens record.
async fn record_golden(state: &Arc<AppState>, spec: &ImportSpec, vol_id: VolumeId, digest: Option<String>) {
    if spec.sha256.is_none() && spec.provenance.is_empty() && spec.parent.is_none() {
        return;
    }
    let Some(dev) = state.volume_manager.lock().await.get_volume(&vol_id) else { return };
    let size = dev.capacity_bytes();
    let sha = match digest {
        Some(d) => d,
        None => match crate::mgmt::goldens::digest(dev).await {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!("import {}: not recorded as a golden: {e}", spec.name);
                return;
            }
        },
    };
    let from = spec.url.as_deref().map(|u| u.split('?').next().unwrap_or(u).to_string());
    let r = crate::mgmt::goldens::GoldenRecord {
        name: spec.name.clone(),
        volume_id: vol_id.0,
        sha256: sha,
        size_bytes: size,
        made_at: now(),
        how: "imported".into(),
        source: None,
        parent: spec.parent.clone(),
        provenance: spec.provenance.clone(),
        made_by: None,
        from,
        namespace: spec.namespace.clone().filter(|n| n != crate::volume::metadata::DEFAULT_NAMESPACE),
    };
    if let Err(e) = crate::mgmt::goldens::record(state, r).await {
        tracing::warn!("import {}: not recorded as a golden: {e}", spec.name);
    }
}

async fn write_and_seal(
    state: &Arc<AppState>,
    spec: &ImportSpec,
    st: &Arc<RwLock<ImportStatus>>,
    origin: Origin<'_>,
) -> Result<(), Fail> {
    let opened = match origin {
        Origin::Path(path) => open_source(path, spec.format.as_deref()).await,
        Origin::Blob(b) => open_input(decode::Input::Blob(b.clone()), spec.format.as_deref(), None)
            .await
            .map_err(|e| format!("blob {}: {e}", b.name())),
        Origin::Volume(v) => open_input(decode::Input::Volume(v.clone()), spec.format.as_deref(), None)
            .await
            .map_err(|e| format!("{}: {e}", v.describe())),
    };
    let (mut src, format) = opened.map_err(|e| Fail::new(Phase::Verify, e))?;
    let vsize = src.virtual_size();
    if vsize == 0 {
        return Err(Fail::new(Phase::Verify, "image is empty"));
    }
    let size = match &spec.size {
        Some(s) => crate::mgmt::config::parse_size(s).map_err(|e| format!("size: {e}"))?.max(vsize),
        None => vsize,
    };
    {
        let mut s = st.write().await;
        s.format = Some(format.to_string());
        s.virtual_size = vsize;
    }

    // 2. The volume.
    let policy = match &spec.redundancy {
        Some(r) => RedundancyPolicy::parse(r)?,
        None => RedundancyPolicy::none(),
    };
    let role = spec.role.as_deref().and_then(crate::drive::slab::SlabRole::parse);
    let vol_id: VolumeId = {
        let mut vm = state.volume_manager.lock().await;
        vm.create_volume_with(&spec.name, size, CreateOptions::redundant(policy).in_role_opt(role))
            .await
            .map_err(|e| format!("create volume: {e}"))?
    };
    if let Err(r) = crate::mgmt::namespaces::settle(state, vol_id, spec.namespace.as_deref()).await {
        return Err(Fail::new(Phase::Write, r.message));
    }
    st.write().await.volume_id = Some(vol_id.0);
    if let Some(who) = &spec.creator {
        state.creators.lock().unwrap_or_else(|e| e.into_inner()).set(
            crate::mgmt::creators::volume(&vol_id.0),
            crate::mgmt::creators::Creator::new(who.clone(), spec.labels.clone()),
        );
    }
    let dev: Arc<dyn BlockDevice> = state
        .volume_manager
        .lock()
        .await
        .get_volume(&vol_id)
        .ok_or_else(|| "volume vanished after create".to_string())?;

    // 3. Only what the image carries, and of that only what is not zero.
    let chunk = src.chunk();
    let mut buf = vec![0u8; chunk as usize];
    let mut off = 0u64;
    let mut written = 0u64;
    let outcome: Result<(), Fail> = async {
        while off < vsize {
            let take = ((vsize - off).min(chunk)) as usize;
            // Reading the image is what it is (a qcow2 that does not decode);
            // writing it is the engine's.
            if src.may_have_data(off, chunk).await.map_err(|e| Fail::new(Phase::Verify, e))? {
                src.read_at(off, &mut buf[..take]).await.map_err(|e| Fail::new(Phase::Verify, e))?;
                if buf[..take].iter().any(|&b| b != 0) {
                    dev.write(off, &buf[..take]).await.map_err(|e| format!("write at {off}: {e}"))?;
                    written += take as u64;
                }
            }
            off += take as u64;
            if off % (64 << 20) < chunk {
                let mut s = st.write().await;
                s.progress_bytes = off;
                s.written_bytes = written;
            }
        }
        dev.flush().await.map_err(|e| e.to_string())?;
        Ok(())
    }
    .await;
    if let Err(e) = outcome {
        // Nothing half-imported survives as a volume.
        let _ = state.volume_manager.lock().await.delete_volume(vol_id).await;
        st.write().await.volume_id = None;
        return Err(e);
    }
    {
        let mut s = st.write().await;
        s.progress_bytes = vsize;
        s.written_bytes = written;
        s.state = ImportState::Sealing;
    }

    // 4. Say what it is, and seal.
    let fs = crate::fs::disk::probe(&dev).await;
    let found = crate::fs::survey::survey(&dev, spec.verify).await;
    drop(dev);
    {
        let mut s = st.write().await;
        s.fs = fs.as_ref().map(|f| f.json());
        s.filesystems = found.clone();
    }
    if let Err(e) = verdict(spec, &found) {
        let _ = state.volume_manager.lock().await.delete_volume(vol_id).await;
        st.write().await.volume_id = None;
        return Err(Fail::new(Phase::Verify, e));
    }
    if let Err(e) = settle_lba(state, spec, st, vol_id, fs.as_ref()).await {
        let _ = state.volume_manager.lock().await.delete_volume(vol_id).await;
        st.write().await.volume_id = None;
        return Err(e.into());
    }
    let digest = match check_digest(state, spec, vol_id).await {
        Ok(d) => d,
        Err(e) => {
            let _ = state.volume_manager.lock().await.delete_volume(vol_id).await;
            st.write().await.volume_id = None;
            return Err(e);
        }
    };
    if spec.seal {
        crate::volume::VolumeManager::seal_volume_detached(&state.volume_manager, vol_id, fs)
            .await.map_err(|e| format!("seal: {e}"))?;
    } else if fs.is_some() {
        state.volume_manager.lock().await.set_fs_info(vol_id, fs).await.map_err(|e| e.to_string())?;
    }
    record_golden(state, spec, vol_id, digest).await;
    Ok(())
}
