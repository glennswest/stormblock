//! TLS 1.3 for NVMe/TCP, by pre-shared key (#822; RFC 8446, NVMe/TCP
//! Transport 1.1 §3.6.1).
//!
//! NVMe/TCP authenticates TLS with a PSK, never a certificate, and rustls
//! has no external PSK. So the part of TLS 1.3 this transport uses is here,
//! on `ring`'s primitives (and [`super::sm`]'s for the last suite), and
//! nothing more:
//!
//! - `psk_dhe_ke` only: a PSK with an ephemeral X25519, P-256 or P-384
//!   exchange. A key that leaks later does not open what was captured.
//! - `TLS_AES_128_GCM_SHA256` or `TLS_AES_256_GCM_SHA384`, whichever the
//!   PSK's hash says.
//! - `TLS_SM4_GCM_SM3` with curveSM2, and nothing else, for an SM key (#874,
//!   RFC 8998): the PSK's hash decides the suite and the groups, so neither
//!   kind of key can be talked into the other's cryptography.
//! - No certificates, no TLS 1.2, no 0-RTT, no tickets, no resumption.
//!
//! The identity the client sends names the host and the subsystem
//! ([`super::psk`]). It is proved by the binder, before anything is
//! answered, so what the handshake accepts is a host that holds its key.
//!
//! [`Reader`] and [`Writer`] are the two halves of a connection, plain or
//! TLS, so everything above them reads and writes PDUs as it always did.
//! Both are cancel-safe: what a dropped future left half done is in them.

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{ready, Context, Poll};

use ring::{aead, agreement, rand::SecureRandom, rand::SystemRandom};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};

use super::auth::{ct_eq, HASH_SHA384};
use super::psk::{tls_digest, tls_hash_len, tls_hmac, TlsPsk, HASH_SM3};
use super::sm;

/// How long a handshake may take.
pub const HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// The first byte of a TLS connection (a handshake record). An NVMe/TCP
/// connection in the clear starts with an ICReq, type 0.
pub const FIRST_BYTE: u8 = CT_HANDSHAKE;

const CT_CCS: u8 = 20;
const CT_ALERT: u8 = 21;
const CT_HANDSHAKE: u8 = 22;
const CT_DATA: u8 = 23;

const HS_CLIENT_HELLO: u8 = 1;
const HS_SERVER_HELLO: u8 = 2;
const HS_NEW_SESSION_TICKET: u8 = 4;
const HS_ENCRYPTED_EXTENSIONS: u8 = 8;
const HS_FINISHED: u8 = 20;
const HS_KEY_UPDATE: u8 = 24;
const HS_MESSAGE_HASH: u8 = 254;

const EXT_SUPPORTED_GROUPS: u16 = 10;
const EXT_PRE_SHARED_KEY: u16 = 41;
const EXT_EARLY_DATA: u16 = 42;
const EXT_SUPPORTED_VERSIONS: u16 = 43;
const EXT_COOKIE: u16 = 44;
const EXT_PSK_MODES: u16 = 45;
const EXT_KEY_SHARE: u16 = 51;

const TLS13: u16 = 0x0304;
const TLS12: u16 = 0x0303;
const PSK_DHE_KE: u8 = 1;

/// SHA-256 of "HelloRetryRequest": a ServerHello's random that says it is one.
const HRR_RANDOM: [u8; 32] = [
    0xCF, 0x21, 0xAD, 0x74, 0xE5, 0x9A, 0x61, 0x11, 0xBE, 0x1D, 0x8C, 0x02, 0x1E, 0x65, 0xB8, 0x91, 0xC2, 0xA2, 0x11,
    0x16, 0x7A, 0xBB, 0x8C, 0x5E, 0x07, 0x9E, 0x09, 0xE2, 0xC8, 0xA8, 0x33, 0x9C,
];

const MAX_PLAIN: usize = 16384;
const MAX_CIPHER: usize = MAX_PLAIN + 256;
const RECORD_HEADER: usize = 5;
const MAX_HANDSHAKE: usize = 16384;
/// What one write encrypts at most.
const WRITE_BATCH: usize = 256 << 10;
/// Records under one key before the sender takes the next (RFC 8446 §5.5:
/// at most 2^24.5 for AES-GCM).
const REKEY_AFTER: u64 = 1 << 24;

/// An alert this side sends, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Alert {
    CloseNotify = 0,
    UnexpectedMessage = 10,
    BadRecordMac = 20,
    RecordOverflow = 22,
    HandshakeFailure = 40,
    IllegalParameter = 47,
    DecodeError = 50,
    DecryptError = 51,
    ProtocolVersion = 70,
    MissingExtension = 109,
    UnknownPskIdentity = 115,
}

fn alert_name(code: u8) -> String {
    match code {
        0 => "close_notify",
        10 => "unexpected_message",
        20 => "bad_record_mac",
        22 => "record_overflow",
        40 => "handshake_failure",
        47 => "illegal_parameter",
        48 => "unknown_ca",
        50 => "decode_error",
        51 => "decrypt_error",
        70 => "protocol_version",
        71 => "insufficient_security",
        80 => "internal_error",
        90 => "user_canceled",
        109 => "missing_extension",
        110 => "unsupported_extension",
        115 => "unknown_psk_identity",
        116 => "certificate_required",
        c => return format!("alert {c}"),
    }
    .to_string()
}

/// A handshake that stops here: the alert to send (none when the peer sent
/// one, or the connection is gone) and the error to report.
struct Stop {
    alert: Option<Alert>,
    error: io::Error,
}

impl Stop {
    fn new(alert: Alert, why: impl Into<String>) -> Self {
        let kind = match alert {
            Alert::DecryptError | Alert::UnknownPskIdentity | Alert::HandshakeFailure => io::ErrorKind::PermissionDenied,
            _ => io::ErrorKind::InvalidData,
        };
        Stop { alert: Some(alert), error: io::Error::new(kind, format!("TLS: {}", why.into())) }
    }
}

impl From<io::Error> for Stop {
    fn from(error: io::Error) -> Self {
        Stop { alert: None, error }
    }
}

type Hs<T> = Result<T, Stop>;

fn peer_alert(body: &[u8]) -> io::Error {
    let code = body.get(1).copied().unwrap_or(80);
    let kind = match code {
        40 | 51 | 115 => io::ErrorKind::PermissionDenied,
        _ => io::ErrorKind::ConnectionAborted,
    };
    io::Error::new(kind, format!("TLS: the peer ended it with {}", alert_name(code)))
}

// ---------------------------------------------------------------- key schedule

fn mac(hash: u8, key: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    tls_hmac(hash, key, parts).expect("a TLS PSK's hash is one of TLS's")
}

fn digest_len(hash: u8) -> usize {
    tls_hash_len(hash).expect("a TLS PSK's hash is one of TLS's")
}

fn digest(hash: u8, data: &[u8]) -> Vec<u8> {
    tls_digest(hash, data).expect("a TLS PSK's hash is one of TLS's")
}

/// HKDF-Expand-Label (RFC 8446 §7.1). Every output here fits the hash's
/// length, so one block of HKDF-Expand is all there is.
fn expand_label(hash: u8, secret: &[u8], label: &str, context: &[u8], len: usize) -> Vec<u8> {
    debug_assert!(len <= digest_len(hash));
    let mut info = Vec::with_capacity(10 + label.len() + context.len());
    info.extend_from_slice(&(len as u16).to_be_bytes());
    info.push(6 + label.len() as u8);
    info.extend_from_slice(b"tls13 ");
    info.extend_from_slice(label.as_bytes());
    info.push(context.len() as u8);
    info.extend_from_slice(context);
    let mut out = mac(hash, secret, &[&info, &[1]]);
    out.truncate(len);
    out
}

/// Derive-Secret, of the transcript so far.
fn derive_secret(hash: u8, secret: &[u8], label: &str, transcript: &[u8]) -> Vec<u8> {
    expand_label(hash, secret, label, &digest(hash, transcript), digest_len(hash))
}

/// A Finished message's (or a binder's) verify data over `transcript`.
fn verify_data(hash: u8, base: &[u8], transcript: &[u8]) -> Vec<u8> {
    let key = expand_label(hash, base, "finished", &[], digest_len(hash));
    mac(hash, &key, &[&digest(hash, transcript)])
}

fn early_secret(p: &TlsPsk) -> Vec<u8> {
    mac(p.hash, &vec![0; digest_len(p.hash)], &[&p.psk])
}

/// The binder over `transcript`, which ends with the truncated ClientHello.
fn binder(p: &TlsPsk, transcript: &[u8]) -> Vec<u8> {
    let key = derive_secret(p.hash, &early_secret(p), "ext binder", &[]);
    verify_data(p.hash, &key, transcript)
}

/// The secrets after a ServerHello.
struct Schedule {
    hash: u8,
    client_hs: Vec<u8>,
    server_hs: Vec<u8>,
    master: Vec<u8>,
}

impl Schedule {
    fn new(p: &TlsPsk, shared: &[u8], hellos: &[u8]) -> Self {
        let h = p.hash;
        let hs = mac(h, &derive_secret(h, &early_secret(p), "derived", &[]), &[shared]);
        Schedule {
            hash: h,
            client_hs: derive_secret(h, &hs, "c hs traffic", hellos),
            server_hs: derive_secret(h, &hs, "s hs traffic", hellos),
            master: mac(h, &derive_secret(h, &hs, "derived", &[]), &[&vec![0; digest_len(h)]]),
        }
    }

    /// The application secrets (client's, server's): of the transcript up to
    /// the server's Finished.
    fn application(&self, transcript: &[u8]) -> (Vec<u8>, Vec<u8>) {
        (
            derive_secret(self.hash, &self.master, "c ap traffic", transcript),
            derive_secret(self.hash, &self.master, "s ap traffic", transcript),
        )
    }
}

// ---------------------------------------------------------------- records

/// A record cipher.
// The default's key stays inline: boxing it would cost every record a hop.
#[allow(clippy::large_enum_variant)]
enum Cipher {
    Aes(aead::LessSafeKey),
    Sm4(Box<sm::Sm4Gcm>),
}

/// Every suite here has a 16-byte tag.
const TAG_LEN: usize = sm::TAG_LEN;

/// One direction's keys.
struct Traffic {
    hash: u8,
    secret: Vec<u8>,
    key: Cipher,
    iv: [u8; 12],
    seq: u64,
}

impl Traffic {
    fn new(hash: u8, secret: Vec<u8>) -> Self {
        let key = if hash == HASH_SM3 {
            let mut key = [0u8; sm::KEY_LEN];
            key.copy_from_slice(&expand_label(hash, &secret, "key", &[], sm::KEY_LEN));
            Cipher::Sm4(Box::new(sm::Sm4Gcm::new(&key)))
        } else {
            let alg = if hash == HASH_SHA384 { &aead::AES_256_GCM } else { &aead::AES_128_GCM };
            let key = expand_label(hash, &secret, "key", &[], alg.key_len());
            Cipher::Aes(aead::LessSafeKey::new(
                aead::UnboundKey::new(alg, &key).expect("the key is the cipher's length"),
            ))
        };
        let mut iv = [0u8; 12];
        iv.copy_from_slice(&expand_label(hash, &secret, "iv", &[], 12));
        Traffic { hash, secret, key, iv, seq: 0 }
    }

    /// The next generation of these keys (a KeyUpdate).
    fn update(&mut self) {
        let next = expand_label(self.hash, &self.secret, "traffic upd", &[], digest_len(self.hash));
        *self = Traffic::new(self.hash, next);
    }

    fn nonce(&mut self) -> [u8; 12] {
        let mut n = self.iv;
        for (b, s) in n[4..].iter_mut().zip(self.seq.to_be_bytes()) {
            *b ^= s;
        }
        // Never wraps: a sender rekeys at 2^24, and 2^64 records of a peer
        // that does not is more than any connection carries.
        self.seq += 1;
        n
    }

    /// Append one record to `out`: `fill` appends its content.
    fn seal(&mut self, kind: u8, out: &mut Vec<u8>, fill: impl FnOnce(&mut Vec<u8>)) -> io::Result<()> {
        let at = out.len();
        out.extend_from_slice(&[0; RECORD_HEADER]);
        fill(out);
        out.push(kind);
        let len = out.len() - at - RECORD_HEADER + TAG_LEN;
        let header = [CT_DATA, 3, 3, (len >> 8) as u8, len as u8];
        out[at..at + RECORD_HEADER].copy_from_slice(&header);
        let nonce = self.nonce();
        let body = &mut out[at + RECORD_HEADER..];
        let failed = || io::Error::other("TLS: a record did not encrypt");
        match &self.key {
            Cipher::Aes(k) => {
                let nonce = aead::Nonce::assume_unique_for_key(nonce);
                let tag =
                    k.seal_in_place_separate_tag(nonce, aead::Aad::from(header), body).map_err(|_| failed())?;
                out.extend_from_slice(tag.as_ref());
            }
            Cipher::Sm4(k) => {
                let tag = k.seal(nonce, &header, body).ok_or_else(failed)?;
                out.extend_from_slice(&tag);
            }
        }
        Ok(())
    }

    /// Decrypt one record in place; its content type and length.
    fn open(&mut self, header: [u8; RECORD_HEADER], body: &mut [u8]) -> Result<(u8, usize), Stop> {
        let nonce = self.nonce();
        let plain = match &self.key {
            Cipher::Aes(k) => {
                k.open_in_place(aead::Nonce::assume_unique_for_key(nonce), aead::Aad::from(header), body).ok()
            }
            Cipher::Sm4(k) => k.open(nonce, &header, body),
        };
        let plain = plain.ok_or_else(|| Stop::new(Alert::BadRecordMac, "a record failed its authentication"))?;
        // The content type is the last byte that is not padding.
        let Some(end) = plain.iter().rposition(|b| *b != 0) else {
            return Err(Stop::new(Alert::UnexpectedMessage, "a record with no content type"));
        };
        if end > MAX_PLAIN {
            return Err(Stop::new(Alert::RecordOverflow, "a record longer than 16 KiB"));
        }
        Ok((plain[end], end))
    }
}

/// The connection while it shakes hands. It reads record by record and
/// never past one, so the application's first record is still in the socket
/// when the handshake is done.
struct Wire<'a, R, W> {
    r: &'a mut R,
    w: &'a mut W,
    read: Option<Traffic>,
    write: Option<Traffic>,
    /// Handshake bytes received and not taken yet.
    pending: Vec<u8>,
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Wire<'_, R, W> {
    /// The next handshake message, header included.
    async fn message(&mut self) -> Hs<Vec<u8>> {
        loop {
            if self.pending.len() >= 4 {
                let len = 4 + u32::from_be_bytes([0, self.pending[1], self.pending[2], self.pending[3]]) as usize;
                if len > MAX_HANDSHAKE {
                    return Err(Stop::new(Alert::DecodeError, format!("a handshake message of {len} bytes")));
                }
                if self.pending.len() >= len {
                    let rest = self.pending.split_off(len);
                    return Ok(std::mem::replace(&mut self.pending, rest));
                }
            }
            let mut header = [0u8; RECORD_HEADER];
            self.r.read_exact(&mut header).await?;
            let len = u16::from_be_bytes([header[3], header[4]]) as usize;
            if header[1] != 3 || len > MAX_CIPHER {
                return Err(Stop::new(Alert::RecordOverflow, "not a TLS record"));
            }
            let mut body = vec![0u8; len];
            self.r.read_exact(&mut body).await?;
            // The one record of middlebox compatibility mode, dropped.
            if header[0] == CT_CCS && body == [1] {
                continue;
            }
            let kind = match self.read.as_mut() {
                Some(t) if header[0] == CT_DATA => {
                    let (kind, len) = t.open(header, &mut body)?;
                    body.truncate(len);
                    kind
                }
                // An alert may come in the clear, from a peer that failed
                // before it had keys.
                _ => header[0],
            };
            match kind {
                CT_HANDSHAKE if self.read.is_none() || header[0] == CT_DATA => {
                    if body.is_empty() {
                        return Err(Stop::new(Alert::UnexpectedMessage, "an empty handshake record"));
                    }
                    self.pending.extend_from_slice(&body);
                }
                CT_ALERT => return Err(peer_alert(&body).into()),
                k => return Err(Stop::new(Alert::UnexpectedMessage, format!("record type {k} in the handshake"))),
            }
        }
    }

    /// The next message, which must be `want`, and the last before its
    /// sender's keys change when `last`.
    async fn expect(&mut self, want: u8, last: bool) -> Hs<Vec<u8>> {
        let m = self.message().await?;
        if m[0] != want {
            return Err(Stop::new(Alert::UnexpectedMessage, format!("handshake message {}, {want} expected", m[0])));
        }
        if last && !self.pending.is_empty() {
            return Err(Stop::new(Alert::UnexpectedMessage, "a handshake message across a key change"));
        }
        Ok(m)
    }

    async fn send(&mut self, kind: u8, content: &[u8]) -> io::Result<()> {
        let mut out = Vec::with_capacity(content.len() + 64);
        match self.write.as_mut() {
            Some(t) => t.seal(kind, &mut out, |o| o.extend_from_slice(content))?,
            None => {
                out.extend_from_slice(&[kind, 3, 3]);
                out.extend_from_slice(&(content.len() as u16).to_be_bytes());
                out.extend_from_slice(content);
            }
        }
        self.w.write_all(&out).await?;
        self.w.flush().await
    }

    /// Tell the peer why, if it is ours to say, and answer the error.
    async fn stop(&mut self, s: Stop) -> io::Error {
        if let Some(a) = s.alert {
            let _ = self.send(CT_ALERT, &[2, a as u8]).await;
        }
        s.error
    }
}

// ---------------------------------------------------------------- messages

/// A cursor over a message; every read is checked.
struct Cur<'a>(&'a [u8]);

impl<'a> Cur<'a> {
    fn take(&mut self, n: usize) -> Hs<&'a [u8]> {
        if self.0.len() < n {
            return Err(Stop::new(Alert::DecodeError, "a message shorter than it says"));
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u8(&mut self) -> Hs<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Hs<u16> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }
    fn vec8(&mut self) -> Hs<Cur<'a>> {
        let n = self.u8()? as usize;
        self.take(n).map(Cur)
    }
    fn vec16(&mut self) -> Hs<Cur<'a>> {
        let n = self.u16()? as usize;
        self.take(n).map(Cur)
    }
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    fn end(&self) -> Hs<()> {
        if self.is_empty() {
            Ok(())
        } else {
            Err(Stop::new(Alert::DecodeError, "bytes after the end of a message"))
        }
    }
    fn u16s(mut self) -> Hs<Vec<u16>> {
        let mut v = Vec::new();
        while !self.is_empty() {
            v.push(self.u16()?);
        }
        Ok(v)
    }
}

/// The extensions of a hello, each once.
fn extensions<'a>(c: &mut Cur<'a>) -> Hs<Vec<(u16, Cur<'a>)>> {
    let mut block = c.vec16()?;
    c.end()?;
    let mut out: Vec<(u16, Cur<'a>)> = Vec::new();
    while !block.is_empty() {
        let kind = block.u16()?;
        let body = block.vec16()?;
        if out.iter().any(|(k, _)| *k == kind) {
            return Err(Stop::new(Alert::IllegalParameter, format!("extension {kind} twice")));
        }
        out.push((kind, body));
    }
    Ok(out)
}

fn push_vec16(out: &mut Vec<u8>, body: &[u8]) {
    out.extend_from_slice(&(body.len() as u16).to_be_bytes());
    out.extend_from_slice(body);
}

fn push_ext(out: &mut Vec<u8>, kind: u16, body: &[u8]) {
    out.extend_from_slice(&kind.to_be_bytes());
    push_vec16(out, body);
}

fn handshake_message(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(4 + body.len());
    m.push(kind);
    m.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
    m.extend_from_slice(body);
    m
}

fn suite_of(hash: u8) -> u16 {
    match hash {
        HASH_SM3 => 0x00C6,
        HASH_SHA384 => 0x1302,
        _ => 0x1301,
    }
}

/// A key exchange group.
#[derive(Clone, Copy)]
enum Group {
    Ring(&'static agreement::Algorithm),
    Sm2,
}

/// This side's half of an exchange.
enum Ephemeral {
    Ring(agreement::EphemeralPrivateKey, &'static agreement::Algorithm),
    Sm2(sm::Exchange),
}

static GROUPS: [(u16, Group); 3] = [
    (0x001D, Group::Ring(&agreement::X25519)),
    (0x0017, Group::Ring(&agreement::ECDH_P256)),
    (0x0018, Group::Ring(&agreement::ECDH_P384)),
];
/// curveSM2.
static SM_GROUPS: [(u16, Group); 1] = [(0x0029, Group::Sm2)];

/// The groups this side takes with a PSK of `hash`, the first preferred.
fn groups(hash: u8) -> &'static [(u16, Group)] {
    if hash == HASH_SM3 { &SM_GROUPS } else { &GROUPS }
}

fn group_names(hash: u8) -> &'static str {
    if hash == HASH_SM3 { "no curveSM2" } else { "none of X25519, P-256 and P-384" }
}

fn random32() -> io::Result<[u8; 32]> {
    let mut r = [0u8; 32];
    SystemRandom::new().fill(&mut r).map_err(|_| io::Error::other("no randomness"))?;
    Ok(r)
}

/// An ephemeral key of `group`, and the public half to send.
fn ephemeral(group: Group) -> io::Result<(Ephemeral, Vec<u8>)> {
    let alg = match group {
        Group::Ring(alg) => alg,
        Group::Sm2 => {
            let key = sm::Exchange::generate()?;
            let public = key.public();
            return Ok((Ephemeral::Sm2(key), public));
        }
    };
    let key = agreement::EphemeralPrivateKey::generate(alg, &SystemRandom::new())
        .map_err(|_| io::Error::other("no ephemeral key"))?;
    let public = key.compute_public_key().map_err(|_| io::Error::other("no ephemeral key"))?.as_ref().to_vec();
    Ok((Ephemeral::Ring(key, alg), public))
}

fn agree(key: Ephemeral, peer: &[u8]) -> Hs<Vec<u8>> {
    let shared = match key {
        Ephemeral::Ring(key, alg) => {
            agreement::agree_ephemeral(key, &agreement::UnparsedPublicKey::new(alg, peer), |s| s.to_vec()).ok()
        }
        Ephemeral::Sm2(key) => key.agree(peer),
    };
    shared.ok_or_else(|| Stop::new(Alert::IllegalParameter, "the peer's key share is not a valid public key"))
}

/// What a server reads in a ClientHello.
struct ClientHello<'a> {
    session_id: &'a [u8],
    suites: Vec<u16>,
    groups: Vec<u16>,
    shares: Vec<(u16, &'a [u8])>,
    identities: Vec<&'a [u8]>,
    binders: Vec<&'a [u8]>,
    /// The message's length without its binders: what each binder covers.
    truncated: usize,
}

fn parse_client_hello(msg: &[u8]) -> Hs<ClientHello<'_>> {
    let missing = |what: &str| Stop::new(Alert::MissingExtension, format!("the ClientHello has no {what}"));
    let mut c = Cur(&msg[4..]);
    c.u16()?; // legacy_version
    c.take(32)?;
    let session_id = c.vec8()?.0;
    let suites = c.vec16()?.u16s()?;
    c.vec8()?; // legacy_compression_methods
    if c.is_empty() {
        return Err(Stop::new(Alert::ProtocolVersion, "the client offers no TLS 1.3"));
    }
    let mut exts = extensions(&mut c)?;
    let last = exts.last().map(|(k, _)| *k);
    let mut get = |kind: u16| exts.iter().position(|(k, _)| *k == kind).map(|i| exts.swap_remove(i).1);

    let versions = match get(EXT_SUPPORTED_VERSIONS) {
        Some(mut v) => v.vec8()?.u16s()?,
        None => Vec::new(),
    };
    if !versions.contains(&TLS13) {
        return Err(Stop::new(Alert::ProtocolVersion, "the client offers no TLS 1.3"));
    }
    if get(EXT_EARLY_DATA).is_some() {
        return Err(Stop::new(Alert::IllegalParameter, "the client sends early data, which NVMe/TCP forbids"));
    }
    let Some(mut psk) = get(EXT_PRE_SHARED_KEY) else {
        return Err(Stop::new(Alert::HandshakeFailure, "the client offers no pre-shared key"));
    };
    if last != Some(EXT_PRE_SHARED_KEY) {
        return Err(Stop::new(Alert::IllegalParameter, "pre_shared_key is not the last extension"));
    }
    let modes = get(EXT_PSK_MODES).ok_or_else(|| missing("psk_key_exchange_modes"))?.vec8()?;
    if !modes.0.contains(&PSK_DHE_KE) {
        return Err(Stop::new(Alert::HandshakeFailure, "the client offers no key exchange with its PSK"));
    }
    let groups = get(EXT_SUPPORTED_GROUPS).ok_or_else(|| missing("supported_groups"))?.vec16()?.u16s()?;
    let mut list = get(EXT_KEY_SHARE).ok_or_else(|| missing("key_share"))?.vec16()?;
    let mut shares = Vec::new();
    while !list.is_empty() {
        shares.push((list.u16()?, list.vec16()?.0));
    }

    let mut ids = psk.vec16()?;
    let mut identities = Vec::new();
    while !ids.is_empty() {
        identities.push(ids.vec16()?.0);
        ids.take(4)?; // obfuscated_ticket_age
    }
    let truncated = msg.len() - psk.0.len();
    let mut list = psk.vec16()?;
    psk.end()?;
    let mut binders = Vec::new();
    while !list.is_empty() {
        binders.push(list.vec8()?.0);
    }
    if identities.is_empty() || identities.len() != binders.len() {
        return Err(Stop::new(Alert::IllegalParameter, "its identities and binders do not match up"));
    }
    Ok(ClientHello { session_id, suites, groups, shares, identities, binders, truncated })
}

/// A ServerHello, or with `share` empty the HelloRetryRequest for `group`.
fn server_hello(random: &[u8; 32], session_id: &[u8], hash: u8, group: u16, share: &[u8], index: u16) -> Vec<u8> {
    let mut b = TLS12.to_be_bytes().to_vec();
    b.extend_from_slice(random);
    b.push(session_id.len() as u8);
    b.extend_from_slice(session_id);
    b.extend_from_slice(&suite_of(hash).to_be_bytes());
    b.push(0);
    let mut ext = Vec::new();
    push_ext(&mut ext, EXT_SUPPORTED_VERSIONS, &TLS13.to_be_bytes());
    let mut ks = group.to_be_bytes().to_vec();
    if !share.is_empty() {
        push_vec16(&mut ks, share);
        push_ext(&mut ext, EXT_PRE_SHARED_KEY, &index.to_be_bytes());
    }
    push_ext(&mut ext, EXT_KEY_SHARE, &ks);
    push_vec16(&mut b, &ext);
    handshake_message(HS_SERVER_HELLO, &b)
}

/// The PSK a ClientHello names, proved by its binder: its index, and what
/// `lookup` answered. `before` is the transcript ahead of this hello.
fn choose_psk<T>(
    hello: &ClientHello<'_>,
    msg: &[u8],
    before: impl Fn(u8) -> Vec<u8>,
    lookup: &impl Fn(&str) -> Option<(T, TlsPsk)>,
) -> Hs<(usize, T, TlsPsk)> {
    for (i, id) in hello.identities.iter().enumerate() {
        let Some((who, psk)) = std::str::from_utf8(id).ok().and_then(lookup) else { continue };
        if !hello.suites.contains(&suite_of(psk.hash)) {
            continue;
        }
        let mut transcript = before(psk.hash);
        transcript.extend_from_slice(&msg[..hello.truncated]);
        if !ct_eq(&binder(&psk, &transcript), hello.binders[i]) {
            return Err(Stop::new(Alert::DecryptError, format!("{:?} is not proved: another key", psk.identity)));
        }
        return Ok((i, who, psk));
    }
    let first = String::from_utf8_lossy(hello.identities[0]);
    let first: String = first.chars().take(300).collect();
    Err(Stop::new(Alert::UnknownPskIdentity, format!("no key here for {first:?}")))
}

/// The transcript a HelloRetryRequest leaves of the hello before it.
fn message_hash(hash: u8, hello: &[u8]) -> Vec<u8> {
    handshake_message(HS_MESSAGE_HASH, &digest(hash, hello))
}

/// The connection's halves once it is TLS.
fn halves<R, W>(r: R, w: W, read: Traffic, write: Traffic, client: bool) -> (TlsReader<R>, TlsWriter<W>) {
    let update = Arc::new(AtomicBool::new(false));
    (TlsReader::new(r, read, update.clone(), client), TlsWriter::new(w, write, update))
}

/// The target's side. `lookup` answers the PSK an identity names, and who
/// that is. The handshake is bounded by [`HANDSHAKE_TIMEOUT`].
pub async fn accept<R, W, T>(
    mut r: R,
    mut w: W,
    lookup: impl Fn(&str) -> Option<(T, TlsPsk)>,
) -> io::Result<(T, TlsReader<R>, TlsWriter<W>)>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let done = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        let mut wire = Wire { r: &mut r, w: &mut w, read: None, write: None, pending: Vec::new() };
        match serve_handshake(&mut wire, &lookup).await {
            Ok(x) => Ok(x),
            Err(s) => Err(wire.stop(s).await),
        }
    });
    let (who, read, write) = done.await.map_err(|_| timed_out())??;
    let (r, w) = halves(r, w, read, write, false);
    Ok((who, r, w))
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, format!("TLS: no handshake within {}s", HANDSHAKE_TIMEOUT.as_secs()))
}

async fn serve_handshake<R, W, T>(
    wire: &mut Wire<'_, R, W>,
    lookup: &impl Fn(&str) -> Option<(T, TlsPsk)>,
) -> Hs<(T, Traffic, Traffic)>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut msg = wire.expect(HS_CLIENT_HELLO, true).await?;
    let mut hello = parse_client_hello(&msg)?;
    let (mut index, mut who, mut psk) = choose_psk(&hello, &msg, |_| Vec::new(), lookup)?;
    let mut transcript = Vec::new();

    let ours = groups(psk.hash);
    let shared_group = |h: &ClientHello<'_>| ours.iter().find(|(g, _)| h.shares.iter().any(|(s, _)| s == g));
    if shared_group(&hello).is_none() {
        // No share of a group we take: ask for one, once.
        let Some((group, _)) = ours.iter().find(|(g, _)| hello.groups.contains(g)) else {
            return Err(Stop::new(Alert::HandshakeFailure, format!("the client takes {}", group_names(psk.hash))));
        };
        let retry = server_hello(&HRR_RANDOM, hello.session_id, psk.hash, *group, &[], 0);
        transcript = message_hash(psk.hash, &msg);
        transcript.extend_from_slice(&retry);
        wire.send(CT_HANDSHAKE, &retry).await?;
        let first = psk;
        msg = wire.expect(HS_CLIENT_HELLO, true).await?;
        hello = parse_client_hello(&msg)?;
        (index, who, psk) = choose_psk(&hello, &msg, |_| transcript.clone(), lookup)?;
        if psk != first || !hello.shares.iter().any(|(g, _)| g == group) {
            return Err(Stop::new(Alert::IllegalParameter, "the second ClientHello is not the one asked for"));
        }
    }
    let Some((group, kind)) = shared_group(&hello) else {
        return Err(Stop::new(Alert::IllegalParameter, "no key share"));
    };
    let peer = hello.shares.iter().find(|(g, _)| g == group).map(|(_, s)| *s).unwrap_or_default();
    let (key, public) = ephemeral(*kind)?;
    let shared = agree(key, peer)?;
    let answer = server_hello(&random32()?, hello.session_id, psk.hash, *group, &public, index as u16);
    transcript.extend_from_slice(&msg);
    transcript.extend_from_slice(&answer);
    wire.send(CT_HANDSHAKE, &answer).await?;

    let keys = Schedule::new(&psk, &shared, &transcript);
    wire.read = Some(Traffic::new(psk.hash, keys.client_hs.clone()));
    wire.write = Some(Traffic::new(psk.hash, keys.server_hs.clone()));
    // EncryptedExtensions (none), Finished: one flight, one record.
    let mut flight = handshake_message(HS_ENCRYPTED_EXTENSIONS, &[0, 0]);
    transcript.extend_from_slice(&flight);
    let fin = handshake_message(HS_FINISHED, &verify_data(psk.hash, &keys.server_hs, &transcript));
    transcript.extend_from_slice(&fin);
    flight.extend_from_slice(&fin);
    wire.send(CT_HANDSHAKE, &flight).await?;

    let (client_ap, server_ap) = keys.application(&transcript);
    wire.write = Some(Traffic::new(psk.hash, server_ap.clone()));
    let fin = wire.expect(HS_FINISHED, true).await?;
    if !ct_eq(&fin[4..], &verify_data(psk.hash, &keys.client_hs, &transcript)) {
        return Err(Stop::new(Alert::DecryptError, "the client's Finished does not match"));
    }
    Ok((who, Traffic::new(psk.hash, client_ap), wire.write.take().unwrap_or_else(|| Traffic::new(psk.hash, server_ap))))
}

/// The host's side: offer `psk`, and take nothing else.
pub async fn connect<R, W>(mut r: R, mut w: W, psk: &TlsPsk) -> io::Result<(TlsReader<R>, TlsWriter<W>)>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let done = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        let mut wire = Wire { r: &mut r, w: &mut w, read: None, write: None, pending: Vec::new() };
        match connect_handshake(&mut wire, psk).await {
            Ok(x) => Ok(x),
            Err(s) => Err(wire.stop(s).await),
        }
    });
    let (read, write) = done.await.map_err(|_| timed_out())??;
    Ok(halves(r, w, read, write, true))
}

/// The ClientHello, its binder in place.
fn client_hello(psk: &TlsPsk, random: &[u8; 32], shares: &[(u16, Vec<u8>)]) -> Vec<u8> {
    let mut b = TLS12.to_be_bytes().to_vec();
    b.extend_from_slice(random);
    b.push(0); // legacy_session_id
    push_vec16(&mut b, &suite_of(psk.hash).to_be_bytes());
    b.extend_from_slice(&[1, 0]); // legacy_compression_methods: null
    let mut ext = Vec::new();
    push_ext(&mut ext, EXT_SUPPORTED_VERSIONS, &[2, 3, 4]);
    let mut groups = Vec::new();
    let mut entries = Vec::new();
    for (g, share) in shares {
        groups.extend_from_slice(&g.to_be_bytes());
        entries.extend_from_slice(&g.to_be_bytes());
        push_vec16(&mut entries, share);
    }
    let mut body = Vec::new();
    push_vec16(&mut body, &groups);
    push_ext(&mut ext, EXT_SUPPORTED_GROUPS, &body);
    body.clear();
    push_vec16(&mut body, &entries);
    push_ext(&mut ext, EXT_KEY_SHARE, &body);
    push_ext(&mut ext, EXT_PSK_MODES, &[1, PSK_DHE_KE]);
    // The identity, its age (0: not a ticket), and room for the binder.
    let len = digest_len(psk.hash);
    let mut ids = Vec::new();
    push_vec16(&mut ids, psk.identity.as_bytes());
    ids.extend_from_slice(&[0; 4]);
    body.clear();
    push_vec16(&mut body, &ids);
    let binders = 2 + 1 + len;
    body.extend_from_slice(&(1 + len as u16).to_be_bytes());
    body.push(len as u8);
    body.extend_from_slice(&vec![0; len]);
    push_ext(&mut ext, EXT_PRE_SHARED_KEY, &body);
    push_vec16(&mut b, &ext);
    let mut msg = handshake_message(HS_CLIENT_HELLO, &b);
    let at = msg.len() - binders;
    let proof = binder(psk, &msg[..at]);
    msg[at + 3..].copy_from_slice(&proof);
    msg
}

async fn connect_handshake<R, W>(wire: &mut Wire<'_, R, W>, psk: &TlsPsk) -> Hs<(Traffic, Traffic)>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut keys = Vec::new();
    let mut shares = Vec::new();
    for (group, kind) in groups(psk.hash).iter().copied() {
        let (key, public) = ephemeral(kind)?;
        keys.push((group, key));
        shares.push((group, public));
    }
    let mut transcript = client_hello(psk, &random32()?, &shares);
    let hello = transcript.clone();
    wire.send(CT_HANDSHAKE, &hello).await?;

    let msg = wire.expect(HS_SERVER_HELLO, true).await?;
    let mut c = Cur(&msg[4..]);
    c.u16()?;
    if c.take(32)? == HRR_RANDOM {
        return Err(Stop::new(Alert::HandshakeFailure, format!("the target takes {}", group_names(psk.hash))));
    }
    c.vec8()?;
    let suite = c.u16()?;
    c.u8()?;
    let (mut version, mut index, mut share) = (None, None, None);
    for (kind, mut body) in extensions(&mut c)? {
        match kind {
            EXT_SUPPORTED_VERSIONS => version = Some(body.u16()?),
            EXT_PRE_SHARED_KEY => index = Some(body.u16()?),
            EXT_KEY_SHARE => share = Some((body.u16()?, body.vec16()?.0)),
            EXT_COOKIE => return Err(Stop::new(Alert::IllegalParameter, "a cookie in a ServerHello")),
            k => return Err(Stop::new(Alert::IllegalParameter, format!("extension {k} in a ServerHello"))),
        }
        body.end()?;
    }
    if version != Some(TLS13) {
        return Err(Stop::new(Alert::ProtocolVersion, "the target did not take TLS 1.3"));
    }
    // Without the PSK there is no knowing who answered.
    if index != Some(0) {
        return Err(Stop::new(Alert::HandshakeFailure, "the target did not take the pre-shared key"));
    }
    if suite != suite_of(psk.hash) {
        return Err(Stop::new(Alert::IllegalParameter, "the target chose a cipher that was not offered"));
    }
    let (group, peer) = share.ok_or_else(|| Stop::new(Alert::MissingExtension, "the ServerHello has no key_share"))?;
    let Some(i) = keys.iter().position(|(g, _)| *g == group) else {
        return Err(Stop::new(Alert::IllegalParameter, "the target chose a group that was not offered"));
    };
    let (_, key) = keys.swap_remove(i);
    let shared = agree(key, peer)?;
    transcript.extend_from_slice(&msg);

    let keys = Schedule::new(psk, &shared, &transcript);
    wire.read = Some(Traffic::new(psk.hash, keys.server_hs.clone()));
    wire.write = Some(Traffic::new(psk.hash, keys.client_hs.clone()));
    let ee = wire.expect(HS_ENCRYPTED_EXTENSIONS, false).await?;
    extensions(&mut Cur(&ee[4..]))?;
    transcript.extend_from_slice(&ee);
    let fin = wire.expect(HS_FINISHED, true).await?;
    if !ct_eq(&fin[4..], &verify_data(psk.hash, &keys.server_hs, &transcript)) {
        return Err(Stop::new(Alert::DecryptError, "the target's Finished does not match"));
    }
    transcript.extend_from_slice(&fin);
    let (client_ap, server_ap) = keys.application(&transcript);
    let ours = handshake_message(HS_FINISHED, &verify_data(psk.hash, &keys.client_hs, &transcript));
    wire.send(CT_HANDSHAKE, &ours).await?;
    Ok((Traffic::new(psk.hash, server_ap), Traffic::new(psk.hash, client_ap)))
}

// ---------------------------------------------------------------- the stream

/// The receiving half of a TLS connection.
pub struct TlsReader<R> {
    inner: R,
    keys: Traffic,
    /// The peer asked for our next keys: the writer sends its KeyUpdate.
    update: Arc<AtomicBool>,
    /// The host's side: a target may send it tickets, which it drops.
    client: bool,
    /// Received, from `head` to `tail`; `ready` is plaintext in it.
    buf: Vec<u8>,
    head: usize,
    tail: usize,
    ready: std::ops::Range<usize>,
    /// Post-handshake bytes of a message not all here yet.
    pending: Vec<u8>,
    closed: bool,
}

impl<R> TlsReader<R> {
    fn new(inner: R, keys: Traffic, update: Arc<AtomicBool>, client: bool) -> Self {
        TlsReader {
            inner,
            keys,
            update,
            client,
            buf: vec![0; 256 << 10],
            head: 0,
            tail: 0,
            ready: 0..0,
            pending: Vec::new(),
            closed: false,
        }
    }

    /// Decrypt the record at `head` if it is all here. False: read more.
    fn next_record(&mut self) -> Result<bool, Stop> {
        let have = self.tail - self.head;
        if have < RECORD_HEADER {
            return Ok(false);
        }
        let at = self.head;
        let header: [u8; RECORD_HEADER] = std::array::from_fn(|i| self.buf[at + i]);
        let len = u16::from_be_bytes([header[3], header[4]]) as usize;
        if header[0] != CT_DATA || len > MAX_CIPHER {
            return Err(Stop::new(Alert::UnexpectedMessage, "a record that is not encrypted"));
        }
        if have < RECORD_HEADER + len {
            return Ok(false);
        }
        let start = at + RECORD_HEADER;
        let (kind, n) = self.keys.open(header, &mut self.buf[start..start + len])?;
        self.head = start + len;
        match kind {
            CT_DATA if self.pending.is_empty() => self.ready = start..start + n,
            CT_ALERT => {
                let body = &self.buf[start..start + n];
                if body.get(1) != Some(&(Alert::CloseNotify as u8)) {
                    return Err(peer_alert(body).into());
                }
                self.closed = true;
            }
            CT_HANDSHAKE if n > 0 => {
                self.pending.extend_from_slice(&self.buf[start..start + n]);
                self.post_handshake()?;
            }
            k => return Err(Stop::new(Alert::UnexpectedMessage, format!("record type {k} out of place"))),
        }
        Ok(true)
    }

    fn post_handshake(&mut self) -> Result<(), Stop> {
        while self.pending.len() >= 4 {
            let len = 4 + u32::from_be_bytes([0, self.pending[1], self.pending[2], self.pending[3]]) as usize;
            if len > MAX_HANDSHAKE {
                return Err(Stop::new(Alert::DecodeError, format!("a handshake message of {len} bytes")));
            }
            if self.pending.len() < len {
                return Ok(());
            }
            let rest = self.pending.split_off(len);
            let msg = std::mem::replace(&mut self.pending, rest);
            match (msg[0], &msg[4..]) {
                (HS_KEY_UPDATE, [ask @ (0 | 1)]) if self.pending.is_empty() => {
                    self.keys.update();
                    if *ask == 1 {
                        self.update.store(true, Ordering::Release);
                    }
                }
                (HS_NEW_SESSION_TICKET, _) if self.client => {}
                (k, _) => {
                    return Err(Stop::new(Alert::UnexpectedMessage, format!("handshake message {k} after the handshake")))
                }
            }
        }
        Ok(())
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for TlsReader<R> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, out: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        loop {
            if !me.ready.is_empty() {
                let n = me.ready.len().min(out.remaining());
                out.put_slice(&me.buf[me.ready.start..me.ready.start + n]);
                me.ready.start += n;
                return Poll::Ready(Ok(()));
            }
            if me.closed || out.remaining() == 0 {
                return Poll::Ready(Ok(()));
            }
            if me.next_record().map_err(|s| s.error)? {
                continue;
            }
            if me.head == me.tail {
                (me.head, me.tail) = (0, 0);
            } else if me.buf.len() - me.head < RECORD_HEADER + MAX_CIPHER {
                me.buf.copy_within(me.head..me.tail, 0);
                (me.head, me.tail) = (0, me.tail - me.head);
            }
            let mut room = ReadBuf::new(&mut me.buf[me.tail..]);
            ready!(Pin::new(&mut me.inner).poll_read(cx, &mut room))?;
            let n = room.filled().len();
            if n == 0 {
                // Gone without a close_notify: what is missing is not known,
                // so it is never read as an orderly end.
                return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
            }
            me.tail += n;
        }
    }
}

/// The sending half of a TLS connection.
pub struct TlsWriter<W> {
    inner: W,
    keys: Traffic,
    update: Arc<AtomicBool>,
    /// Encrypted, sent up to `sent`.
    out: Vec<u8>,
    sent: usize,
    closing: bool,
}

impl<W> TlsWriter<W> {
    fn new(inner: W, keys: Traffic, update: Arc<AtomicBool>) -> Self {
        TlsWriter { inner, keys, update, out: Vec::new(), sent: 0, closing: false }
    }

    /// Encrypt what `bufs` holds, up to [`WRITE_BATCH`]; how much that was.
    fn encrypt(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        let total = bufs.iter().map(|b| b.len()).sum::<usize>().min(WRITE_BATCH);
        let (mut left, mut buf, mut at) = (total, 0, 0);
        while left > 0 {
            if self.keys.seq >= REKEY_AFTER || self.update.swap(false, Ordering::AcqRel) {
                self.keys.seal(CT_HANDSHAKE, &mut self.out, |o| o.extend_from_slice(&[HS_KEY_UPDATE, 0, 0, 1, 0]))?;
                self.keys.update();
            }
            let mut take = left.min(MAX_PLAIN);
            left -= take;
            self.keys.seal(CT_DATA, &mut self.out, |o| {
                while take > 0 {
                    let n = take.min(bufs[buf].len() - at);
                    o.extend_from_slice(&bufs[buf][at..at + n]);
                    (take, at) = (take - n, at + n);
                    if at == bufs[buf].len() {
                        (buf, at) = (buf + 1, 0);
                    }
                }
            })?;
        }
        Ok(total)
    }
}

impl<W: AsyncWrite + Unpin> TlsWriter<W> {
    fn poll_drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.sent < self.out.len() {
            let n = ready!(Pin::new(&mut self.inner).poll_write(cx, &self.out[self.sent..]))?;
            if n == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.sent += n;
        }
        self.out.clear();
        self.sent = 0;
        Poll::Ready(Ok(()))
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for TlsWriter<W> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.poll_write_vectored(cx, &[io::IoSlice::new(buf)])
    }

    fn poll_write_vectored(self: Pin<&mut Self>, cx: &mut Context<'_>, bufs: &[io::IoSlice<'_>]) -> Poll<io::Result<usize>> {
        let me = self.get_mut();
        ready!(me.poll_drain(cx))?;
        let n = me.encrypt(bufs)?;
        // Encrypted is accepted: what the socket has no room for now goes
        // with the next write or flush.
        if let Poll::Ready(Err(e)) = me.poll_drain(cx) {
            return Poll::Ready(Err(e));
        }
        Poll::Ready(Ok(n))
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        ready!(me.poll_drain(cx))?;
        Pin::new(&mut me.inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        if !me.closing {
            me.keys.seal(CT_ALERT, &mut me.out, |o| o.extend_from_slice(&[1, Alert::CloseNotify as u8]))?;
            me.closing = true;
        }
        ready!(me.poll_drain(cx))?;
        Pin::new(&mut me.inner).poll_shutdown(cx)
    }
}

/// A connection's receiving half, in the clear or TLS.
pub enum Reader {
    Plain(OwnedReadHalf),
    Tls(Box<TlsReader<OwnedReadHalf>>),
}

impl AsyncRead for Reader {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Reader::Plain(r) => Pin::new(r).poll_read(cx, buf),
            Reader::Tls(r) => Pin::new(r.as_mut()).poll_read(cx, buf),
        }
    }
}

/// A connection's sending half, in the clear or TLS.
pub enum Writer {
    Plain(OwnedWriteHalf),
    Tls(Box<TlsWriter<OwnedWriteHalf>>),
}

macro_rules! each_writer {
    ($me:expr, $w:ident => $e:expr) => {
        match $me.get_mut() {
            Writer::Plain(w) => {
                let $w = Pin::new(w);
                $e
            }
            Writer::Tls(w) => {
                let $w = Pin::new(w.as_mut());
                $e
            }
        }
    };
}

impl AsyncWrite for Writer {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        each_writer!(self, w => w.poll_write(cx, buf))
    }
    fn poll_write_vectored(self: Pin<&mut Self>, cx: &mut Context<'_>, bufs: &[io::IoSlice<'_>]) -> Poll<io::Result<usize>> {
        each_writer!(self, w => w.poll_write_vectored(cx, bufs))
    }
    fn is_write_vectored(&self) -> bool {
        true
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        each_writer!(self, w => w.poll_flush(cx))
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        each_writer!(self, w => w.poll_shutdown(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::super::auth::HASH_SHA256;
    use super::*;
    use crate::target::nvmeof::psk::TlsKey;

    const HOST: &str = "nqn.2014-08.org.nvmexpress:uuid:host-a";
    const SUB: &str = "nqn.2024.io.stormblock:default:host:1";

    fn unhex(s: &str) -> Vec<u8> {
        hex::decode(s.replace([' ', '\n'], "")).unwrap()
    }

    /// RFC 8448 §3: the key schedule from the ECDHE secret, with no PSK (a
    /// PSK of zeros), and the server's handshake keys.
    #[test]
    fn the_key_schedule_is_rfc_8448s() {
        let none = TlsPsk { identity: String::new(), hash: HASH_SHA256, psk: vec![0; 32] };
        assert_eq!(
            early_secret(&none),
            unhex("33ad0a1c607ec03b09e6cd9893680ce210adf300aa1f2660e1b22e10f170f92a")
        );
        assert_eq!(
            derive_secret(HASH_SHA256, &early_secret(&none), "derived", &[]),
            unhex("6f2615a108c702c5678f54fc9dbab69716c076189c48250cebeac3576c3611ba")
        );
        let secret = unhex("b67b7d690cc16c4e75e54213cb2d37b4e9c912bcded9105d42befd59d391ad38");
        assert_eq!(expand_label(HASH_SHA256, &secret, "key", &[], 16), unhex("3fce516009c21727d0f2e4e86ee403bc"));
        assert_eq!(expand_label(HASH_SHA256, &secret, "iv", &[], 12), unhex("5d313eb2671276ee13000b30"));
    }

    fn keys(key: &TlsKey) -> impl Fn(&str) -> Option<(String, TlsPsk)> + '_ {
        |id| key.psk_named(id, HOST, SUB).map(|p| (HOST.to_string(), p))
    }

    /// Both sides of a handshake over a pipe.
    async fn pair(
        psk: TlsPsk,
        server: TlsKey,
    ) -> (
        io::Result<(TlsReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>, TlsWriter<tokio::io::WriteHalf<tokio::io::DuplexStream>>)>,
        io::Result<(String, TlsReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>, TlsWriter<tokio::io::WriteHalf<tokio::io::DuplexStream>>)>,
    ) {
        let (a, b) = tokio::io::duplex(64 << 10);
        let (ar, aw) = tokio::io::split(a);
        let (br, bw) = tokio::io::split(b);
        tokio::join!(connect(ar, aw, &psk), accept(br, bw, keys(&server)))
    }

    #[tokio::test]
    async fn every_suite_carries_data_both_ways() {
        // 48 bytes of key: SHA-384 and AES-256.
        let long = "NVMeTLSkey-1:02:VRLbtnN9AQb2WXW3c9+wEf/DRLz0QuLdbYvEhwtdWwP/w0S89ELi3W2LxIcLXVsDn8kXZQ==:";
        for key in [TlsKey::generate(), TlsKey::parse(long).unwrap(), TlsKey::generate_sm()] {
            let (c, s) = pair(key.psk(HOST, SUB).unwrap(), key.clone()).await;
            let ((mut cr, mut cw), (who, mut sr, mut sw)) = (c.unwrap(), s.unwrap());
            assert_eq!(who, HOST);
            let data: Vec<u8> = (0..1_000_003u32).map(|i| (i * 7 + (i >> 8)) as u8).collect();
            let sent = data.clone();
            let up = tokio::spawn(async move {
                cw.write_all(&sent).await.unwrap();
                cw.shutdown().await.unwrap();
            });
            let mut got = Vec::new();
            sr.read_to_end(&mut got).await.unwrap();
            assert!(got == data, "what was sent is what arrived");
            up.await.unwrap();
            sw.write_all(b"answer").await.unwrap();
            sw.flush().await.unwrap();
            let mut back = [0u8; 6];
            cr.read_exact(&mut back).await.unwrap();
            assert_eq!(&back, b"answer");
            // Dropped without a close_notify is a cut, not an end.
            drop((sr, sw));
            assert_eq!(cr.read(&mut back).await.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        }
    }

    #[tokio::test]
    async fn another_key_or_another_host_is_refused() {
        let (mine, other) = (TlsKey::generate(), TlsKey::generate());
        // The right name with another key: the binder does not match.
        let mut forged = other.psk(HOST, SUB).unwrap();
        forged.identity = mine.psk(HOST, SUB).unwrap().identity;
        let (c, s) = pair(forged, mine.clone()).await;
        assert_eq!(s.err().unwrap().kind(), io::ErrorKind::PermissionDenied);
        assert!(c.err().unwrap().to_string().contains("decrypt_error"));
        // A name the target has no key for.
        let (c, s) = pair(mine.psk("nqn.x:b", SUB).unwrap(), mine).await;
        assert!(s.err().unwrap().to_string().contains("no key here"));
        assert!(c.err().unwrap().to_string().contains("unknown_psk_identity"));
    }

    /// A key of one kind opens nothing with the other's cryptography, even
    /// from a client that gives the right identity and key for it.
    #[tokio::test]
    async fn neither_kind_of_key_takes_the_others_suite() {
        for (key, other) in [(TlsKey::generate_sm(), HASH_SHA256), (TlsKey::generate(), HASH_SM3)] {
            let mut psk = key.psk(HOST, SUB).unwrap();
            psk.hash = other;
            let (c, s) = pair(psk, key).await;
            assert!(c.is_err() && s.is_err());
        }
        // The suite right and the group not: refused, not negotiated.
        let key = TlsKey::generate_sm();
        let psk = key.psk(HOST, SUB).unwrap();
        let (_, x25519) = ephemeral(GROUPS[0].1).unwrap();
        let hello = client_hello(&psk, &[7; 32], &[(GROUPS[0].0, x25519)]);
        let (a, b) = tokio::io::duplex(64 << 10);
        let (br, bw) = tokio::io::split(b);
        let (_ar, mut aw) = tokio::io::split(a);
        let mut record = vec![CT_HANDSHAKE, 3, 3];
        push_vec16(&mut record, &hello);
        aw.write_all(&record).await.unwrap();
        let e = accept(br, bw, keys(&key)).await.err().unwrap();
        assert!(e.to_string().contains("curveSM2"), "{e}");
    }

    #[tokio::test]
    async fn keys_change_under_way() {
        for key in [TlsKey::generate(), TlsKey::generate_sm()] {
            keys_change(key).await;
        }
    }

    async fn keys_change(key: TlsKey) {
        let (c, s) = pair(key.psk(HOST, SUB).unwrap(), key).await;
        let ((mut cr, mut cw), (_, mut sr, mut sw)) = (c.unwrap(), s.unwrap());
        let mut b = [0u8; 4];
        // The sender's own, at its record limit.
        cw.keys.seq = 0;
        cw.update.store(true, Ordering::Release);
        for word in [b"one.", b"two."] {
            cw.write_all(word).await.unwrap();
            cw.flush().await.unwrap();
            sr.read_exact(&mut b).await.unwrap();
            assert_eq!(&b, word);
        }
        // One the peer asks for: this side's writer answers with its own.
        cw.keys.seal(CT_HANDSHAKE, &mut cw.out, |o| o.extend_from_slice(&[HS_KEY_UPDATE, 0, 0, 1, 1])).unwrap();
        cw.keys.update();
        cw.write_all(b"ask.").await.unwrap();
        cw.flush().await.unwrap();
        sr.read_exact(&mut b).await.unwrap();
        assert!(sw.update.load(Ordering::Acquire));
        sw.write_all(b"done").await.unwrap();
        sw.flush().await.unwrap();
        cr.read_exact(&mut b).await.unwrap();
        assert_eq!(&b, b"done");
        assert!(!sw.update.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn a_changed_record_is_refused() {
        for key in [TlsKey::generate(), TlsKey::generate_sm()] {
            let (c, s) = pair(key.psk(HOST, SUB).unwrap(), key).await;
            let ((_cr, mut cw), (_, mut sr, _sw)) = (c.unwrap(), s.unwrap());
            cw.encrypt(&[io::IoSlice::new(b"data")]).unwrap();
            let n = cw.out.len();
            cw.out[n - 1] ^= 1;
            cw.flush().await.unwrap();
            assert_eq!(sr.read(&mut [0u8; 8]).await.unwrap_err().kind(), io::ErrorKind::InvalidData);
        }
    }

    /// Any bytes at all: an error, never a panic.
    #[tokio::test]
    async fn garbage_is_an_error() {
        use rand::{Rng, SeedableRng};
        let mut rng = rand::rngs::StdRng::seed_from_u64(822);
        let key = TlsKey::generate();
        let psk = key.psk(HOST, SUB).unwrap();
        let shares: Vec<(u16, Vec<u8>)> = GROUPS.iter().map(|(g, a)| (*g, ephemeral(*a).unwrap().1)).collect();
        let good = client_hello(&psk, &[7; 32], &shares);
        assert!(parse_client_hello(&good).is_ok());
        for n in 4..good.len() {
            assert!(parse_client_hello(&good[..n]).is_err(), "cut at {n}");
        }
        for _ in 0..5000 {
            let mut m = good.clone();
            for _ in 0..rng.gen_range(1..4) {
                let at = rng.gen_range(4..m.len());
                m[at] = rng.gen();
            }
            if let Ok(h) = parse_client_hello(&m) {
                let _ = choose_psk(&h, &m, |_| Vec::new(), &keys(&key));
            }
        }
    }

    /// The other implementation: OpenSSL's command line, as the client (it
    /// offers a post-quantum share first, and one group of ours by a
    /// HelloRetryRequest) and as the server. `STORMBLOCK_OPENSSL=1` makes its
    /// absence a failure.
    #[tokio::test(flavor = "multi_thread")]
    async fn openssl_agrees() {
        use std::process::Stdio;
        if std::process::Command::new("openssl").arg("version").output().map(|o| !o.status.success()).unwrap_or(true) {
            assert!(std::env::var_os("STORMBLOCK_OPENSSL").is_none(), "no openssl command");
            eprintln!("SKIPPED: no openssl command");
            return;
        }
        let key = TlsKey::generate();
        let psk = key.psk(HOST, SUB).unwrap();
        let secret = hex::encode(&psk.psk);
        let suite = "TLS_AES_128_GCM_SHA256";
        // As the client; P-521 first and alone in key_share forces the retry.
        for groups in ["X25519:P-256", "P-521:P-384"] {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let at = l.local_addr().unwrap().to_string();
            let mut child = tokio::process::Command::new("openssl")
                .args(["s_client", "-quiet", "-tls1_3", "-connect", &at, "-ciphersuites", suite, "-groups", groups])
                .args(["-psk_identity", &psk.identity, "-psk", &secret])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let (r, w) = l.accept().await.unwrap().0.into_split();
            let (_, mut r, mut w) = accept(r, w, keys(&key)).await.unwrap_or_else(|e| panic!("{groups}: {e}"));
            w.write_all(b"from the target\n").await.unwrap();
            w.flush().await.unwrap();
            child.stdin.as_mut().unwrap().write_all(b"from openssl\n").await.unwrap();
            let mut got = [0u8; 13];
            r.read_exact(&mut got).await.unwrap();
            assert_eq!(&got, b"from openssl\n");
            let mut got = [0u8; 16];
            child.stdout.as_mut().unwrap().read_exact(&mut got).await.unwrap();
            assert_eq!(&got, b"from the target\n");
        }
        // As the server, which sends tickets.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port().to_string();
        let mut child = tokio::process::Command::new("openssl")
            .args(["s_server", "-quiet", "-nocert", "-tls1_3", "-accept", &port, "-ciphersuites", suite])
            .args(["-psk_identity", &psk.identity, "-psk", &secret])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stream = None;
        for _ in 0..100 {
            match tokio::net::TcpStream::connect(format!("127.0.0.1:{port}")).await {
                Ok(s) => {
                    stream = Some(s);
                    break;
                }
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
            }
        }
        let (r, w) = stream.expect("openssl s_server listens").into_split();
        let (mut r, mut w) = connect(r, w, &psk).await.unwrap();
        w.write_all(b"from the host\n").await.unwrap();
        w.flush().await.unwrap();
        let mut got = [0u8; 14];
        child.stdout.as_mut().unwrap().read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"from the host\n");
        child.stdin.as_mut().unwrap().write_all(b"from openssl\n").await.unwrap();
        let mut got = [0u8; 13];
        r.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"from openssl\n");
    }

    /// `psk` as the session file OpenSSL's `-psk_session` reads: the only way
    /// to give its command line an external PSK that is not SHA-256's.
    fn session_file(psk: &TlsPsk) -> String {
        use base64::Engine;
        let mut body = vec![2, 1, 1, 2, 2, 3, 4, 4, 2]; // version 1, TLS 1.3, the cipher
        body.extend_from_slice(&suite_of(psk.hash).to_be_bytes());
        body.extend_from_slice(&[4, 0, 4, psk.psk.len() as u8]); // no session id, the PSK
        body.extend_from_slice(&psk.psk);
        let mut der = vec![0x30, body.len() as u8];
        der.extend_from_slice(&body);
        let b64 = base64::engine::general_purpose::STANDARD.encode(der);
        let lines: Vec<&str> = b64.as_bytes().chunks(64).map(|c| std::str::from_utf8(c).unwrap()).collect();
        format!("-----BEGIN SSL SESSION PARAMETERS-----\n{}\n-----END SSL SESSION PARAMETERS-----\n", lines.join("\n"))
    }

    /// The other implementation of RFC 8998: Tongsuo's `openssl` command
    /// (`STORMBLOCK_TONGSUO`, its path; `ci-nvme-sm-verify.sh` builds it), as
    /// the client, by its own share and by a HelloRetryRequest, and as the
    /// server.
    #[tokio::test(flavor = "multi_thread")]
    async fn tongsuo_agrees() {
        use std::process::Stdio;
        let Some(tool) = std::env::var_os("STORMBLOCK_TONGSUO") else {
            eprintln!("SKIPPED: no STORMBLOCK_TONGSUO");
            return;
        };
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("psk.pem");
        let key = TlsKey::generate_sm();
        let psk = key.psk(HOST, SUB).unwrap();
        std::fs::write(&file, session_file(&psk)).unwrap();
        let command = |args: &[&str]| {
            let mut c = tokio::process::Command::new(&tool);
            c.args(args)
                .args(["-quiet", "-tls1_3", "-ciphersuites", "TLS_SM4_GCM_SM3", "-psk_identity", &psk.identity])
                .arg("-psk_session")
                .arg(&file)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .kill_on_drop(true);
            c.spawn().unwrap()
        };
        for groups in ["curveSM2", "X25519:curveSM2"] {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let at = l.local_addr().unwrap().to_string();
            let mut child = command(&["s_client", "-connect", &at, "-groups", groups]);
            let (r, w) = l.accept().await.unwrap().0.into_split();
            let (_, mut r, mut w) = accept(r, w, keys(&key)).await.unwrap_or_else(|e| panic!("{groups}: {e}"));
            w.write_all(b"from the target\n").await.unwrap();
            w.flush().await.unwrap();
            child.stdin.as_mut().unwrap().write_all(b"from tongsuo\n").await.unwrap();
            let mut got = [0u8; 13];
            r.read_exact(&mut got).await.unwrap();
            assert_eq!(&got, b"from tongsuo\n");
            let mut got = [0u8; 16];
            child.stdout.as_mut().unwrap().read_exact(&mut got).await.unwrap();
            assert_eq!(&got, b"from the target\n");
        }
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port().to_string();
        let mut child = command(&["s_server", "-nocert", "-accept", &port, "-groups", "curveSM2"]);
        let mut stream = None;
        for _ in 0..100 {
            match tokio::net::TcpStream::connect(format!("127.0.0.1:{port}")).await {
                Ok(s) => {
                    stream = Some(s);
                    break;
                }
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
            }
        }
        let (r, w) = stream.expect("s_server listens").into_split();
        let (mut r, mut w) = connect(r, w, &psk).await.unwrap();
        w.write_all(b"from the host\n").await.unwrap();
        w.flush().await.unwrap();
        let mut got = [0u8; 14];
        child.stdout.as_mut().unwrap().read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"from the host\n");
        child.stdin.as_mut().unwrap().write_all(b"from tongsuo\n").await.unwrap();
        let mut got = [0u8; 13];
        r.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"from tongsuo\n");
    }
}
