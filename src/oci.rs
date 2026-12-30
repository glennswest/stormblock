//! An OCI registry, read (#877): what turns `registry/name@sha256:…` into a
//! manifest, a config and layers, each checked by its digest.
//!
//! The distribution API's pull half and nothing more: a manifest (an index is
//! resolved to this machine's platform), a blob, and the token a registry
//! sends the client away for (`WWW-Authenticate`). A layer is never held: it
//! is hashed, decompressed (gzip, zstd, or plain tar, told by its first
//! bytes) and hashed again as it goes past, so both its digest and its diff id
//! are known when the last byte has been unpacked, before anything is sealed.

use std::io::{self, BufRead, Read};
use std::time::Duration;

use base64::Engine as _;
use bytes::{Buf, Bytes};
use hyper::header::{HeaderValue, ACCEPT, AUTHORIZATION};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncRead;
use tokio::sync::mpsc;

use crate::http::{Client, Headers};

/// The manifest types a pull understands: OCI and Docker schema 2.
const MANIFESTS: &str = "application/vnd.oci.image.index.v1+json, \
     application/vnd.oci.image.manifest.v1+json, \
     application/vnd.docker.distribution.manifest.list.v2+json, \
     application/vnd.docker.distribution.manifest.v2+json";

/// Registries refuse a manifest over 4 MiB; a config is bounded alike.
const MAX_JSON: usize = 8 * 1024 * 1024;

/// Buffers between the download, the decoder and the unpacker.
const QUEUE: usize = 16;
const STEP: usize = 256 * 1024;

/// Why a pull failed: the HTTP status to answer with, and a sentence.
#[derive(Debug, Clone, PartialEq)]
pub struct OciError(pub u16, pub String);

impl std::fmt::Display for OciError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.1)
    }
}

fn bad(m: impl Into<String>) -> OciError {
    OciError(400, m.into())
}

fn gateway(m: impl Into<String>) -> OciError {
    OciError(502, m.into())
}

/// `sha256:<64 lower-case hex>`, the only digest taken.
pub fn valid_digest(d: &str) -> bool {
    d.strip_prefix("sha256:").is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

pub fn sha256(b: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(b)))
}

/// `host[:port]/name[:tag][@digest]`, the host always said.
#[derive(Debug, Clone, PartialEq)]
pub struct Reference {
    pub registry: String,
    pub name: String,
    pub tag: Option<String>,
    pub digest: Option<String>,
}

impl Reference {
    pub fn parse(s: &str) -> Result<Reference, OciError> {
        let s = s.trim();
        let s = s.strip_prefix("docker://").unwrap_or(s);
        let (rest, digest) = match s.split_once('@') {
            Some((r, d)) if valid_digest(d) => (r, Some(d.to_string())),
            Some((_, d)) => return Err(bad(format!("{d:?} is not a sha256 digest"))),
            None => (s, None),
        };
        let Some((registry, path)) = rest.split_once('/') else {
            return Err(bad(format!("{s:?} names no registry: host/name:tag, or host/name@sha256:…")));
        };
        if !(registry.contains('.') || registry.contains(':') || registry == "localhost") {
            return Err(bad(format!("{s:?} names no registry ({registry:?} is not a host): host/name:tag")));
        }
        let host_ok = registry.bytes().all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b));
        let (name, tag) = match path.rsplit_once(':') {
            Some((n, t)) => (n, Some(t.to_string())),
            None => (path, None),
        };
        let name_ok = !name.is_empty()
            && name.split('/').all(|p| {
                !p.is_empty() && !p.starts_with('.') && p.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
            });
        let tag_ok = tag.as_deref().is_none_or(|t| {
            !t.is_empty() && t.len() <= 128 && !t.starts_with(['.', '-']) && t.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        });
        if !host_ok || !name_ok || !tag_ok {
            return Err(bad(format!("{s:?} is not an image reference")));
        }
        let name = if registry == "docker.io" && !name.contains('/') { format!("library/{name}") } else { name.to_string() };
        Ok(Reference { registry: registry.to_string(), name, tag, digest })
    }

    /// What the manifest is asked for by: the digest when there is one.
    fn wanted(&self) -> &str {
        self.digest.as_deref().or(self.tag.as_deref()).unwrap_or("latest")
    }

    fn host(&self) -> &str {
        if self.registry == "docker.io" { "registry-1.docker.io" } else { &self.registry }
    }
}

impl std::fmt::Display for Reference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.registry, self.name)?;
        if let Some(t) = &self.tag {
            write!(f, ":{t}")?;
        }
        match &self.digest {
            Some(d) => write!(f, "@{d}"),
            None if self.tag.is_none() => f.write_str(":latest"),
            None => Ok(()),
        }
    }
}

/// Who pulls. Held for the pull, never recorded and never printed.
#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Credentials {
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    /// A bearer token, sent as it is.
    #[serde(default)]
    pub token: Option<String>,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Credentials(..)")
    }
}

impl Credentials {
    fn basic(&self) -> Option<String> {
        let (u, p) = (self.username.as_deref()?, self.password.as_deref().unwrap_or(""));
        Some(format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"))))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Platform {
    #[serde(default)]
    pub architecture: String,
    #[serde(default)]
    pub os: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

impl Platform {
    /// This machine's, in OCI's words.
    pub fn here() -> Platform {
        let architecture = match std::env::consts::ARCH {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            a => a,
        };
        Platform { architecture: architecture.into(), os: "linux".into(), variant: None }
    }

    /// `linux/arm64[/v8]`.
    pub fn parse(s: &str) -> Result<Platform, OciError> {
        let mut p = s.split('/');
        match (p.next(), p.next(), p.next(), p.next()) {
            (Some(os), Some(arch), variant, None) if !os.is_empty() && !arch.is_empty() => {
                Ok(Platform { architecture: arch.into(), os: os.into(), variant: variant.map(str::to_string) })
            }
            _ => Err(bad(format!("platform {s:?}: os/architecture[/variant]"))),
        }
    }

    fn takes(&self, other: &Platform) -> bool {
        self.os == other.os && self.architecture == other.architecture && (self.variant.is_none() || self.variant == other.variant)
    }
}

impl std::fmt::Display for Platform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.os, self.architecture)?;
        self.variant.as_ref().map_or(Ok(()), |v| write!(f, "/{v}"))
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Descriptor {
    #[serde(default)]
    pub media_type: String,
    pub digest: String,
    pub size: u64,
    #[serde(default)]
    pub platform: Option<Platform>,
}

#[derive(Debug, Deserialize)]
struct Document {
    #[serde(default)]
    config: Option<Descriptor>,
    #[serde(default)]
    layers: Vec<Descriptor>,
    #[serde(default)]
    manifests: Option<Vec<Descriptor>>,
}

#[derive(Debug, Deserialize)]
struct ConfigDoc {
    #[serde(default)]
    architecture: String,
    #[serde(default)]
    os: String,
    #[serde(default)]
    rootfs: RootFs,
}

#[derive(Debug, Default, Deserialize)]
struct RootFs {
    #[serde(default)]
    diff_ids: Vec<String>,
}

/// One layer to lay down: its blob, and what it is once decompressed.
#[derive(Debug, Clone)]
pub struct Layer {
    pub blob: Descriptor,
    pub diff_id: String,
    /// The OCI chain id: this layer on top of those below it.
    pub chain_id: String,
}

/// An image, resolved: everything but its layers' bytes.
#[derive(Debug, Clone)]
pub struct Image {
    /// The digest of `manifest`.
    pub digest: String,
    /// The index it was found in, when it was.
    pub index_digest: Option<String>,
    pub manifest: String,
    pub config_digest: String,
    pub config: String,
    pub platform: Platform,
    pub layers: Vec<Layer>,
}

/// Each layer's chain id from the diff ids (OCI image-spec, "Layer ChainID").
pub fn chain_ids(diff_ids: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(diff_ids.len());
    for d in diff_ids {
        let c = match out.last() {
            None => d.clone(),
            Some(below) => sha256(format!("{below} {d}").as_bytes()),
        };
        out.push(c);
    }
    out
}

/// A repository of a registry, for one pull.
pub struct Registry {
    http: Client,
    base: String,
    name: String,
    creds: Credentials,
    /// The `Authorization` the registry took last.
    authorization: tokio::sync::Mutex<Option<HeaderValue>>,
}

impl Registry {
    /// `plain`: speak http. A registry on this machine (`localhost`,
    /// 127.0.0.0/8, `[::1]`) is spoken to in http unless it is told not to.
    pub fn open(r: &Reference, creds: Credentials, plain: Option<bool>, cas: &[Vec<u8>]) -> Result<Registry, OciError> {
        let host = r.host();
        let here = ["localhost", "127.", "[::1]"].iter().any(|p| host.starts_with(p));
        let scheme = if plain.unwrap_or(here) { "http" } else { "https" };
        let mut b = Client::builder().timeout(Duration::from_secs(60));
        for ca in cas {
            b = b.add_root_certificate_pem(ca.clone());
        }
        let http = b.build().map_err(|e| OciError(500, format!("registry client: {e}")))?;
        let authorization = match &creds.token {
            Some(t) => Some(secret(&format!("Bearer {t}"))?),
            None => None,
        };
        Ok(Registry {
            http,
            base: format!("{scheme}://{host}"),
            name: r.name.clone(),
            creds,
            authorization: tokio::sync::Mutex::new(authorization),
        })
    }

    fn url(&self, what: &str) -> String {
        format!("{}/v2/{}/{what}", self.base, self.name)
    }

    async fn headers(&self, accept: Option<&'static str>) -> Headers {
        let mut h: Headers = Vec::new();
        if let Some(a) = accept {
            h.push((ACCEPT, HeaderValue::from_static(a)));
        }
        if let Some(a) = self.authorization.lock().await.clone() {
            h.push((AUTHORIZATION, a));
        }
        h
    }

    /// A GET or HEAD, with the registry's token fetched when it asks for one.
    async fn ask(&self, head: bool, url: &str, accept: Option<&'static str>) -> Result<crate::http::Response, OciError> {
        let mut renewed = false;
        loop {
            let r = if head { self.http.head(url) } else { self.http.get(url) };
            let r = r
                .headers(self.headers(accept).await)
                .max_body(MAX_JSON)
                .send()
                .await
                .map_err(|e| gateway(format!("{url}: {e}")))?;
            if r.status().as_u16() != 401 || renewed {
                return Ok(r);
            }
            let Some(challenge) = r.header("www-authenticate").map(str::to_string) else {
                return Err(OciError(401, format!("{url}: 401, and the registry does not say how to sign in")));
            };
            let a = self.sign_in(&challenge).await?;
            *self.authorization.lock().await = Some(a);
            renewed = true;
        }
    }

    /// Answer a `WWW-Authenticate`: Basic with the credentials, Bearer with a
    /// token from the realm it names.
    async fn sign_in(&self, challenge: &str) -> Result<HeaderValue, OciError> {
        let (scheme, params) = parse_challenge(challenge);
        if scheme.eq_ignore_ascii_case("basic") {
            let b = self.creds.basic().ok_or_else(|| OciError(401, format!("{} wants a user and a password", self.base)))?;
            return secret(&b);
        }
        if !scheme.eq_ignore_ascii_case("bearer") {
            return Err(OciError(401, format!("{} asks for {scheme:?}, which is not spoken here", self.base)));
        }
        let get = |k: &str| params.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v.as_str());
        let realm = get("realm").ok_or_else(|| gateway(format!("{}: a Bearer challenge with no realm", self.base)))?;
        // The password goes to the realm: never in the clear for a registry
        // that is not itself.
        if self.base.starts_with("https://") && !realm.starts_with("https://") {
            return Err(gateway(format!("{} sends its sign-in to {realm}, which is not https", self.base)));
        }
        let scope = get("scope").map(str::to_string).unwrap_or_else(|| format!("repository:{}:pull", self.name));
        let mut url = format!("{realm}{}scope={}", if realm.contains('?') { "&" } else { "?" }, urlencode(&scope));
        if let Some(s) = get("service") {
            url.push_str(&format!("&service={}", urlencode(s)));
        }
        let mut h: Headers = Vec::new();
        if let Some(b) = self.creds.basic() {
            h.push((AUTHORIZATION, secret(&b)?));
        }
        let r = self.http.get(&url).headers(h).max_body(MAX_JSON).send().await.map_err(|e| gateway(format!("{realm}: {e}")))?;
        let code = r.status().as_u16();
        if !r.status().is_success() {
            return Err(OciError(if matches!(code, 401 | 403) { 401 } else { 502 }, format!("{realm} gave no token for {}: HTTP {code}", self.name)));
        }
        #[derive(Deserialize)]
        struct Token {
            token: Option<String>,
            access_token: Option<String>,
        }
        let t: Token = r.json().await.map_err(|e| gateway(format!("{realm}: {e}")))?;
        let t = t.token.or(t.access_token).ok_or_else(|| gateway(format!("{realm} answered without a token")))?;
        secret(&format!("Bearer {t}"))
    }

    async fn json(&self, what: &str, accept: Option<&'static str>, digest: Option<&str>) -> Result<Bytes, OciError> {
        let url = self.url(what);
        let r = self.ask(false, &url, accept).await?;
        let code = r.status().as_u16();
        if !r.status().is_success() {
            let to = match code {
                401 | 403 | 404 => code,
                _ => 502,
            };
            return Err(OciError(to, format!("{url}: HTTP {code}")));
        }
        let body = r.bytes();
        if let Some(d) = digest {
            let got = sha256(&body);
            if got != d {
                return Err(gateway(format!("{url}: the bytes are {got}, not {d}")));
            }
        }
        Ok(body)
    }

    async fn manifest(&self, by: &str) -> Result<(String, Bytes, Document), OciError> {
        let pinned = by.contains(':').then_some(by);
        let b = self.json(&format!("manifests/{by}"), Some(MANIFESTS), pinned).await?;
        let doc: Document = serde_json::from_slice(&b).map_err(|e| gateway(format!("{} manifest {by}: {e}", self.name)))?;
        Ok((sha256(&b), b, doc))
    }

    /// The image `r` names, for `platform`.
    pub async fn resolve(&self, r: &Reference, platform: &Platform) -> Result<Image, OciError> {
        let (mut digest, mut bytes, mut doc) = self.manifest(r.wanted()).await?;
        let mut index_digest = None;
        if let Some(list) = doc.manifests.take() {
            let found = list
                .iter()
                .find(|d| d.platform.as_ref().is_some_and(|p| platform.takes(p)))
                .ok_or_else(|| {
                    let has: Vec<String> = list.iter().filter_map(|d| d.platform.as_ref()).map(|p| p.to_string()).collect();
                    OciError(404, format!("{r} has no image for {platform} (it has {})", has.join(", ")))
                })?;
            if !valid_digest(&found.digest) {
                return Err(gateway(format!("{r}: {:?} is not a sha256 digest", found.digest)));
            }
            index_digest = Some(digest);
            (digest, bytes, doc) = self.manifest(&found.digest).await?;
        }
        let config = doc.config.ok_or_else(|| gateway(format!("{r}: a manifest with no config is not an image")))?;
        for d in doc.layers.iter().chain([&config]) {
            if !valid_digest(&d.digest) {
                return Err(gateway(format!("{r}: {:?} is not a sha256 digest", d.digest)));
            }
        }
        let cfg = self.json(&format!("blobs/{}", config.digest), None, Some(&config.digest)).await?;
        let parsed: ConfigDoc = serde_json::from_slice(&cfg).map_err(|e| gateway(format!("{r}: its config: {e}")))?;
        let diff_ids = parsed.rootfs.diff_ids;
        if diff_ids.len() != doc.layers.len() || !diff_ids.iter().all(|d| valid_digest(d)) {
            return Err(gateway(format!("{r}: {} layers and {} diff ids: not a container image", doc.layers.len(), diff_ids.len())));
        }
        let layers = doc
            .layers
            .into_iter()
            .zip(&diff_ids)
            .zip(chain_ids(&diff_ids))
            .map(|((blob, diff_id), chain_id)| Layer { blob, diff_id: diff_id.clone(), chain_id })
            .collect();
        let text = |b: Bytes, what: &str| String::from_utf8(b.to_vec()).map_err(|_| gateway(format!("{r}: its {what} is not text")));
        Ok(Image {
            digest,
            index_digest,
            manifest: text(bytes, "manifest")?,
            config_digest: config.digest,
            config: text(cfg, "config")?,
            platform: Platform { architecture: parsed.architecture, os: parsed.os, variant: None },
            layers,
        })
    }

    /// Send a blob's bytes into `tx` as they arrive, resumed when cut off.
    pub async fn blob(&self, digest: &str, tx: mpsc::Sender<Bytes>) -> Result<u64, OciError> {
        let url = self.url(&format!("blobs/{digest}"));
        // A token outlives a manifest, not always the layers before this one:
        // asked again here, where it can be, and not in the middle of a body.
        let probe = self.ask(true, &url, None).await?;
        if matches!(probe.status().as_u16(), 401 | 404) {
            return Err(OciError(probe.status().as_u16(), format!("{url}: HTTP {}", probe.status())));
        }
        self.http.get_to_channel_with(&url, self.headers(None).await, tx).await.map_err(|e| gateway(format!("{url}: {e}")))
    }
}

/// A header value no log prints.
fn secret(v: &str) -> Result<HeaderValue, OciError> {
    let mut h = HeaderValue::from_str(v).map_err(|_| bad("the credentials hold a character no header can carry"))?;
    h.set_sensitive(true);
    Ok(h)
}

/// `Bearer realm="…",service="…",scope="a:b:c,d"`: the scheme and its
/// parameters, a comma inside quotes part of the value.
fn parse_challenge(s: &str) -> (String, Vec<(String, String)>) {
    let (scheme, mut rest) = s.trim().split_once(' ').unwrap_or((s.trim(), ""));
    let mut out = Vec::new();
    while let Some((name, after)) = rest.split_once('=') {
        let name = name.trim_matches([' ', ',']).to_string();
        let value;
        if let Some(q) = after.strip_prefix('"') {
            let end = q.find('"').unwrap_or(q.len());
            value = q[..end].to_string();
            rest = q.get(end + 1..).unwrap_or("");
        } else {
            let end = after.find(',').unwrap_or(after.len());
            value = after[..end].trim().to_string();
            rest = &after[end..];
        }
        out.push((name, value));
    }
    (scheme.to_string(), out)
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

// ------------------------------------------------------------------ layers

/// What went past the decoder.
#[derive(Debug, Clone, PartialEq)]
pub struct Passed {
    /// sha256 of the bytes as they came: the blob's digest.
    pub digest: String,
    pub size: u64,
    /// sha256 of the tar: the diff id.
    pub diff_id: String,
    pub tar_bytes: u64,
}

/// The bytes of a channel, read on a blocking thread and hashed as they go.
struct Tap {
    rx: mpsc::Receiver<Bytes>,
    cur: Bytes,
    hash: Sha256,
    size: u64,
}

impl Tap {
    fn next(&mut self) -> Option<Bytes> {
        loop {
            let b = self.rx.blocking_recv()?;
            if !b.is_empty() {
                self.hash.update(&b);
                self.size += b.len() as u64;
                return Some(b);
            }
        }
    }

    /// The first `n` bytes without taking them (fewer at the end).
    fn peek(&mut self, n: usize) -> &[u8] {
        while self.cur.len() < n {
            let Some(b) = self.next() else { break };
            self.cur = if self.cur.is_empty() { b } else { [&self.cur[..], &b[..]].concat().into() };
        }
        &self.cur[..n.min(self.cur.len())]
    }
}

impl Read for Tap {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let b = self.fill_buf()?;
        let n = b.len().min(out.len());
        out[..n].copy_from_slice(&b[..n]);
        self.consume(n);
        Ok(n)
    }
}

impl BufRead for Tap {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.cur.is_empty() {
            self.cur = self.next().unwrap_or_default();
        }
        Ok(&self.cur)
    }

    fn consume(&mut self, n: usize) {
        self.cur.advance(n);
    }
}

fn pump(from: &mut dyn Read, buf: &mut [u8], out: &mut dyn FnMut(&[u8])) -> io::Result<()> {
    loop {
        match from.read(buf) {
            Ok(0) => return Ok(()),
            Ok(n) => out(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Every frame of a zstd stream: `zstd:chunked` layers are one frame a file,
/// with skippable frames for their table of contents.
fn unzstd(src: &mut Tap, buf: &mut [u8], out: &mut dyn FnMut(&[u8])) -> io::Result<()> {
    use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
    use ruzstd::decoding::{FrameDecoder, StreamingDecoder};
    let mut frames = FrameDecoder::new();
    while !src.fill_buf()?.is_empty() {
        let skip = match StreamingDecoder::new_with_decoder(&mut *src, &mut frames) {
            Ok(mut d) => {
                pump(&mut d, buf, out)?;
                continue;
            }
            Err(FrameDecoderError::ReadFrameHeaderError(ReadFrameHeaderError::SkipFrame { length, .. })) => u64::from(length),
            Err(e) => return Err(io::Error::other(format!("zstd: {e}"))),
        };
        if io::copy(&mut src.by_ref().take(skip), &mut io::sink())? != skip {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    }
    Ok(())
}

/// Decompress and hash `rx` on a blocking thread. The reader gives the tar;
/// the handle, once the channel is at its end, what went past. The reader
/// may be dropped early (a tar's reader stops at its trailer): the rest is
/// still hashed.
pub fn decode(rx: mpsc::Receiver<Bytes>) -> (impl AsyncRead + Unpin + Send + 'static, tokio::task::JoinHandle<Result<Passed, String>>) {
    let (tx, out) = mpsc::channel::<Bytes>(QUEUE);
    let work = tokio::task::spawn_blocking(move || {
        let mut src = Tap { rx, cur: Bytes::new(), hash: Sha256::new(), size: 0 };
        let mut tar = Sha256::new();
        let mut tar_bytes = 0u64;
        let mut tx = Some(tx);
        let mut buf = vec![0u8; STEP];
        let mut take = |b: &[u8]| {
            tar.update(b);
            tar_bytes += b.len() as u64;
            if tx.as_ref().is_some_and(|t| t.blocking_send(Bytes::copy_from_slice(b)).is_err()) {
                tx = None;
            }
        };
        let magic: [u8; 4] = {
            let m = src.peek(4);
            let mut a = [0u8; 4];
            a[..m.len()].copy_from_slice(m);
            a
        };
        let r = if magic[..2] == [0x1f, 0x8b] {
            pump(&mut flate2::bufread::MultiGzDecoder::new(&mut src), &mut buf, &mut take)
        } else if magic == [0x28, 0xb5, 0x2f, 0xfd] || (magic[0] & 0xf0 == 0x50 && magic[1..] == [0x2a, 0x4d, 0x18]) {
            unzstd(&mut src, &mut buf, &mut take)
        } else {
            pump(&mut src, &mut buf, &mut take)
        };
        r.map_err(|e| format!("decompressing: {e}"))?;
        while src.next().is_some() {}
        Ok(Passed {
            digest: format!("sha256:{}", hex::encode(src.hash.finalize())),
            size: src.size,
            diff_id: format!("sha256:{}", hex::encode(tar.finalize())),
            tar_bytes,
        })
    });
    let stream = futures_util::stream::unfold(out, |mut out| async move { out.recv().await.map(|b| (Ok::<_, io::Error>(b), out)) });
    (tokio_util::io::StreamReader::new(Box::pin(stream)), work)
}

/// The channel a layer's bytes go into.
pub fn channel() -> (mpsc::Sender<Bytes>, mpsc::Receiver<Bytes>) {
    mpsc::channel(QUEUE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tokio::io::AsyncReadExt;

    #[test]
    fn references_name_their_registry() {
        let d = format!("sha256:{}", "a".repeat(64));
        let r = Reference::parse("quay.io:443/fedora/fedora:44").unwrap();
        assert_eq!((r.registry.as_str(), r.name.as_str(), r.tag.as_deref()), ("quay.io:443", "fedora/fedora", Some("44")));
        assert_eq!(r.wanted(), "44");
        let r = Reference::parse(&format!("forge1.g8.lo:5000/a/b:t@{d}")).unwrap();
        assert_eq!(r.wanted(), d);
        assert_eq!(r.to_string(), format!("forge1.g8.lo:5000/a/b:t@{d}"));
        let r = Reference::parse("docker.io/alpine").unwrap();
        assert_eq!((r.name.as_str(), r.host(), r.wanted()), ("library/alpine", "registry-1.docker.io", "latest"));
        for no in ["fedora:44", "library/fedora", "h.io/", "h.io/A:1", "h.io/a@sha256:12", "h.io/a:", "h.io/../v2/x", "h.io?x/a", "h.io/a:t/../b"] {
            assert!(Reference::parse(no).is_err(), "{no}");
        }
    }

    #[test]
    fn a_challenge_keeps_the_commas_in_its_quotes() {
        let (s, p) = parse_challenge(r#"Bearer realm="https://a.io/token",service="r.io",scope="repository:x/y:pull,push""#);
        assert_eq!(s, "Bearer");
        assert_eq!(p[0], ("realm".into(), "https://a.io/token".into()));
        assert_eq!(p[2], ("scope".into(), "repository:x/y:pull,push".into()));
        assert_eq!(parse_challenge("Basic realm=x"), ("Basic".into(), vec![("realm".into(), "x".into())]));
        assert_eq!(parse_challenge("Negotiate"), ("Negotiate".into(), vec![]));
        assert_eq!(parse_challenge("Bearer realm=\"open"), ("Bearer".into(), vec![("realm".into(), "open".into())]));
    }

    #[test]
    fn chain_ids_are_the_specs() {
        let a = sha256(b"a");
        let b = sha256(b"b");
        let c = chain_ids(&[a.clone(), b.clone()]);
        assert_eq!(c[0], a);
        assert_eq!(c[1], sha256(format!("{a} {b}").as_bytes()));
    }

    #[test]
    fn platforms_match_by_what_was_asked() {
        let has = Platform { architecture: "arm64".into(), os: "linux".into(), variant: Some("v8".into()) };
        assert!(Platform::parse("linux/arm64").unwrap().takes(&has));
        assert!(!Platform::parse("linux/arm64/v7").unwrap().takes(&has));
        assert!(!Platform::parse("linux/amd64").unwrap().takes(&has));
        assert!(Platform::parse("linux").is_err());
    }

    #[test]
    fn credentials_are_not_printed() {
        let c = Credentials { username: Some("u".into()), password: Some("EXAMPLE".into()), token: None };
        assert!(!format!("{c:?}").contains("EXAMPLE"));
    }

    async fn through(pieces: Vec<Vec<u8>>) -> (Vec<u8>, Result<Passed, String>) {
        let (tx, rx) = channel();
        let (mut r, work) = decode(rx);
        let send = tokio::spawn(async move {
            for p in pieces {
                if tx.send(p.into()).await.is_err() {
                    return;
                }
            }
        });
        let mut got = Vec::new();
        r.read_to_end(&mut got).await.unwrap();
        send.await.unwrap();
        (got, work.await.unwrap())
    }

    fn gz(b: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(b).unwrap();
        e.finish().unwrap()
    }

    fn zst(b: &[u8]) -> Vec<u8> {
        ruzstd::encoding::compress_to_vec(b, ruzstd::encoding::CompressionLevel::Fastest)
    }

    #[tokio::test]
    async fn a_layer_is_told_by_its_first_bytes_and_hashed_both_ways() {
        let tar: Vec<u8> = (0..700_000u32).map(|i| (i / 97) as u8).collect();
        let half = tar.len() / 2;
        // One frame a part and a skippable frame between them and at the
        // end, as zstd:chunked writes a layer.
        let skip = [&[0x5e, 0x2a, 0x4d, 0x18, 5, 0, 0, 0][..], b"table"].concat();
        let chunked = [zst(&tar[..half]), skip.clone(), zst(&tar[half..]), skip].concat();
        for blob in [tar.clone(), gz(&tar), [gz(&tar[..half]), gz(&tar[half..])].concat(), zst(&tar), chunked] {
            // The first bytes one at a time: the magic is found across them.
            let mut pieces: Vec<Vec<u8>> = blob[..6].iter().map(|b| vec![*b]).collect();
            pieces.extend(blob[6..].chunks(10_007).map(<[u8]>::to_vec));
            let (got, passed) = through(pieces).await;
            let p = passed.unwrap();
            assert!(got == tar, "the tar comes out whole");
            assert_eq!((p.digest, p.size), (sha256(&blob), blob.len() as u64));
            assert_eq!((p.diff_id, p.tar_bytes), (sha256(&tar), tar.len() as u64));
        }
    }

    #[tokio::test]
    async fn a_layer_cut_short_is_an_error() {
        let tar = vec![7u8; 400_000];
        for whole in [gz(&tar), zst(&tar)] {
            let cut = whole[..whole.len() - 5].to_vec();
            assert!(through(vec![cut]).await.1.is_err());
        }
    }

    #[tokio::test]
    async fn a_reader_that_stops_early_still_gets_the_whole_digest() {
        let tar = vec![1u8; 3_000_000];
        let blob = gz(&tar);
        let (tx, rx) = channel();
        let (mut r, work) = decode(rx);
        let b = blob.clone();
        let send = tokio::spawn(async move { tx.send(b.into()).await.is_ok() });
        let mut first = [0u8; 512];
        r.read_exact(&mut first).await.unwrap();
        drop(r);
        assert!(send.await.unwrap());
        let p = work.await.unwrap().unwrap();
        assert_eq!((p.digest, p.diff_id), (sha256(&blob), sha256(&tar)));
    }
}
