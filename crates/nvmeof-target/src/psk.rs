//! NVMe/TCP TLS pre-shared keys (#822): the configured PSK's interchange
//! format, the retained PSK, and the TLS PSK with its identity (NVMe/TCP
//! Transport 1.1 §3.6.1, TP 8011 and TP 8018).
//!
//! One configured key belongs to one host. The TLS PSK a connection uses is
//! derived from it for one (host NQN, subsystem NQN) pair, and the identity
//! the client sends in the clear names both. So one key serves every
//! subsystem of the node, and a PSK made for one is no use at another.
//!
//! What a Linux host derives depends on its libnvme: identity version 1
//! (with a digest), version 0 (without), and version 1 as libnvme computed
//! it before its HKDF labels carried their length bytes (`--compat` now).
//! All three are derived from the same key, and a target takes each. The
//! vectors in the tests are libnvme's and the kernel's.

use crate::auth::{hash_len, hmac, HASH_SHA256, HASH_SHA384};

/// What opens a configured PSK in its interchange format.
pub const PREFIX: &str = "NVMeTLSkey-1:";

/// A host's configured TLS PSK.
#[derive(Clone, PartialEq, Eq)]
pub struct TlsKey {
    key: Vec<u8>,
    /// The hash that makes the retained PSK; 0 = the key is the retained PSK.
    transform: u8,
}

impl std::fmt::Debug for TlsKey {
    // A key never reaches a log line through `{:?}`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TlsKey(<{} bytes>, hmac {})", self.key.len(), self.transform)
    }
}

/// A PSK as TLS uses it: for one host, one subsystem and one cipher suite.
#[derive(Clone, PartialEq, Eq)]
pub struct TlsPsk {
    /// The PSK identity, sent in the clear.
    pub identity: String,
    /// `HASH_SHA256` (TLS_AES_128_GCM_SHA256) or `HASH_SHA384`
    /// (TLS_AES_256_GCM_SHA384).
    pub hash: u8,
    pub psk: Vec<u8>,
}

impl std::fmt::Debug for TlsPsk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TlsPsk({:?}, hash {}, <{} bytes>)", self.identity, self.hash, self.psk.len())
    }
}

impl TlsKey {
    /// A fresh random 32-byte key with a SHA-256 transform: what
    /// `nvme gen-tls-key` makes, and what every GnuTLS and OpenSSL takes.
    pub fn generate() -> Self {
        use rand::RngCore;
        let mut key = vec![0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut key);
        TlsKey { key, transform: HASH_SHA256 }
    }

    /// Parse `NVMeTLSkey-1:<hh>:<base64(key ‖ crc32)>:` (the trailing colon
    /// optional), checking the length its hash asks for and its CRC. An
    /// error never carries the key.
    pub fn parse(text: &str) -> Result<Self, String> {
        use base64::Engine;
        let rest = text.trim().strip_prefix(PREFIX).ok_or("an NVMe TLS key starts with NVMeTLSkey-1:")?;
        let (hh, b64) = rest.split_once(':').ok_or("NVMeTLSkey-1:<hh>:<key>: expected")?;
        let transform: u8 = hh.parse().map_err(|_| "its hash id is not a number".to_string())?;
        let raw = base64::engine::general_purpose::STANDARD
            .decode(b64.strip_suffix(':').unwrap_or(b64))
            .map_err(|_| "its key is not base64".to_string())?;
        let want: &[usize] = match transform {
            0 => &[32, 48],
            HASH_SHA256 => &[32],
            HASH_SHA384 => &[48],
            _ => return Err(format!("unknown hash id {transform}")),
        };
        if raw.len() < 4 || !want.contains(&(raw.len() - 4)) {
            return Err(format!("its key is {} bytes; {want:?} (+4 CRC) expected", raw.len()));
        }
        let (key, crc) = raw.split_at(raw.len() - 4);
        if crc32fast::hash(key).to_le_bytes() != crc {
            return Err("its CRC does not match its key".into());
        }
        Ok(TlsKey { key: key.to_vec(), transform })
    }

    /// The interchange form `nvme check-tls-key --keydata` takes.
    pub fn to_secret(&self) -> String {
        use base64::Engine;
        let mut raw = self.key.clone();
        raw.extend_from_slice(&crc32fast::hash(&self.key).to_le_bytes());
        format!("{PREFIX}{:02}:{}:", self.transform, base64::engine::general_purpose::STANDARD.encode(raw))
    }

    /// The hash of the cipher suite this key's PSKs are for.
    pub fn cipher_hash(&self) -> u8 {
        match self.transform {
            0 if self.key.len() == 48 => HASH_SHA384,
            0 => HASH_SHA256,
            t => t,
        }
    }

    /// The PSK this side offers when it is the host: identity version 1.
    pub fn psk(&self, hostnqn: &str, subnqn: &str) -> Option<TlsPsk> {
        self.derive(hostnqn, subnqn, 1, false)
    }

    /// The PSK `identity` names for this host and subsystem, whichever way
    /// the host's tools derived it; `None` when it is not this key's.
    pub fn psk_named(&self, identity: &str, hostnqn: &str, subnqn: &str) -> Option<TlsPsk> {
        [(1, false), (0, false), (1, true)]
            .into_iter()
            .filter_map(|(version, compat)| self.derive(hostnqn, subnqn, version, compat))
            .find(|p| p.identity == identity)
    }

    fn derive(&self, hostnqn: &str, subnqn: &str, version: u8, compat: bool) -> Option<TlsPsk> {
        use base64::Engine;
        let retained = match self.transform {
            0 => self.key.clone(),
            h => derive_label(h, &self.key, "tls13 HostNQN", hostnqn, compat)?,
        };
        let hash = self.cipher_hash();
        let names = format!("NVMe{version}R{hash:02} {hostnqn} {subnqn}");
        let (identity, context) = if version == 0 {
            (names.clone(), names)
        } else {
            let d = hmac(hash, &retained, &[hostnqn.as_bytes(), b" ", subnqn.as_bytes(), b" NVMe-over-Fabrics"])?;
            let digest = base64::engine::general_purpose::STANDARD.encode(d);
            (format!("{names} {digest}"), format!("{hash:02} {digest}"))
        };
        let psk = derive_label(hash, &retained, "tls13 nvme-tls-psk", &context, compat)?;
        Some(TlsPsk { identity, hash, psk })
    }
}

/// HKDF-Extract with a zero salt, then HKDF-Expand-Label for one hash length
/// of output. `compat`: libnvme's older HkdfLabel, the length little-endian
/// and neither the label nor the context preceded by its own. `None` for a
/// context longer than its length byte can say.
fn derive_label(hash: u8, key: &[u8], label: &str, context: &str, compat: bool) -> Option<Vec<u8>> {
    let len = hash_len(hash)?;
    let prk = hmac(hash, &vec![0u8; len], &[key])?;
    let mut info = Vec::with_capacity(4 + label.len() + context.len());
    if compat {
        info.extend_from_slice(&(len as u16).to_le_bytes());
        info.extend_from_slice(label.as_bytes());
        info.extend_from_slice(context.as_bytes());
    } else {
        info.extend_from_slice(&(len as u16).to_be_bytes());
        info.push(u8::try_from(label.len()).ok()?);
        info.extend_from_slice(label.as_bytes());
        info.push(u8::try_from(context.len()).ok()?);
        info.extend_from_slice(context.as_bytes());
    }
    hmac(hash, &prk, &[&info, &[1]])
}

/// The host and subsystem NQNs an identity names: `NVMe<v>R<hh> <host> <sub>`,
/// with a digest after them in version 1. A generated PSK (`G`, from secure
/// channel concatenation) is not one of ours.
pub fn parse_identity(identity: &str) -> Option<(&str, &str)> {
    let mut parts = identity.split(' ');
    let digest = match parts.next()? {
        "NVMe0R01" | "NVMe0R02" => false,
        "NVMe1R01" | "NVMe1R02" => true,
        _ => return None,
    };
    let (host, sub) = (parts.next()?, parts.next()?);
    if digest {
        parts.next().filter(|d| !d.is_empty())?;
    }
    (parts.next().is_none() && !host.is_empty() && !sub.is_empty()).then_some((host, sub))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: &str = "nqn.psk-test-host";
    const SUB: &str = "nqn.psk-test-subsys";
    const KEY_256: &str = "NVMeTLSkey-1:01:VRLbtnN9AQb2WXW3c9+wEf/DRLz0QuLdbYvEhwtdWwNf9LrZ:";
    const KEY_384: &str = "NVMeTLSkey-1:02:VRLbtnN9AQb2WXW3c9+wEf/DRLz0QuLdbYvEhwtdWwP/w0S89ELi3W2LxIcLXVsDn8kXZQ==:";

    /// libnvme's `test/psk.c`: the interchange form, and the identities both
    /// as it derives them now and as it did before.
    #[test]
    fn keys_and_identities_are_libnvmes() {
        for (key, now, before) in [
            (
                KEY_256,
                "NVMe1R01 nqn.psk-test-host nqn.psk-test-subsys iSbjiStwJ/1TrTvDlt2fjFmzvsytOJelidNnA+X5lEU=",
                "NVMe1R01 nqn.psk-test-host nqn.psk-test-subsys 66GuqV08TsAGII39teWUfwQwizjv06Jy8jOcX3NAAzM=",
            ),
            (
                KEY_384,
                "NVMe1R02 nqn.psk-test-host nqn.psk-test-subsys QhW2+Rp6RzHlNtCslyRxMnwJ11tKKhz8JCAQpQ+XUD8f9td1VeH5h53yz2wKJG1a",
                "NVMe1R02 nqn.psk-test-host nqn.psk-test-subsys RsKmYJ3nAn1ApjjMloJFbAkLPivONDAX/xW327YBUsn2eGShXSjCZvBaOxscLqmz",
            ),
        ] {
            let k = TlsKey::parse(key).unwrap();
            assert_eq!(k.to_secret(), key);
            assert_eq!(k.psk(HOST, SUB).unwrap().identity, now);
            assert_eq!(k.psk_named(now, HOST, SUB), k.psk(HOST, SUB));
            let old = k.psk_named(before, HOST, SUB).expect("an older libnvme's identity");
            assert_ne!(old.psk, k.psk(HOST, SUB).unwrap().psk);
            assert_eq!(parse_identity(now), Some((HOST, SUB)));
        }
    }

    /// The kernel's `drivers/nvme/common/tests/auth_kunit.c`: from the input
    /// PSK and its digest to the TLS PSK.
    #[test]
    fn the_tls_psk_is_the_kernels() {
        for (hash, input, digest, want) in [
            (
                HASH_SHA256,
                "1733c59fa7f48fcf37f5f26fc4ff0268ad4f78e030f4f3b0bfd1d47e7bb1447a",
                "OldoKuTfKddMuyCznAZojkWD7P4D9/AtzDzLimtOxqI=",
                "3c17da628474a04d2247c4cab47968c915388193f7c071bd9489cc3666cd7cc8",
            ),
            (
                HASH_SHA384,
                "f14b2dd3234c459694d3bc63f8968bd6b37c2c6de849e22e118749001ce4bbe8640b9e3a748cb11ce4b1d71d359cce39",
                "cffMWk8TSS7HOQebjgYEIkrPrjWPV4JE5cdPB8WhEvY4JBW5YynKyv66XscN4A9n",
                "2774753233537b3fa50eb7d16a8e43457d85f4906c005b2236616c5d80939d0898fff15bb8b77119d2be0aac423e7590",
            ),
        ] {
            let got = derive_label(
                hash,
                &hex::decode(input).unwrap(),
                "tls13 nvme-tls-psk",
                &format!("{hash:02} {digest}"),
                false,
            );
            assert_eq!(hex::encode(got.unwrap()), want);
        }
    }

    #[test]
    fn a_key_is_one_hosts_and_a_psk_one_subsystems() {
        let k = TlsKey::generate();
        assert_eq!(TlsKey::parse(&k.to_secret()).unwrap(), k);
        let a = k.psk("nqn.a", "nqn.s").unwrap();
        assert_eq!(a.psk.len(), 32);
        for other in [k.psk("nqn.b", "nqn.s"), k.psk("nqn.a", "nqn.t"), TlsKey::generate().psk("nqn.a", "nqn.s")] {
            assert_ne!(other.unwrap().psk, a.psk);
        }
        assert!(k.psk_named(&a.identity, "nqn.b", "nqn.s").is_none());
        // Version 0 names no digest, and is taken too.
        assert!(k.psk_named("NVMe0R01 nqn.a nqn.s", "nqn.a", "nqn.s").is_some());
    }

    #[test]
    fn a_bad_key_is_refused_without_being_repeated() {
        let good = TlsKey::generate().to_secret();
        let b64 = good.trim_start_matches("NVMeTLSkey-1:01:").trim_end_matches(':').to_string();
        assert!(!format!("{:?}", TlsKey::parse(&good).unwrap()).contains(&b64));
        for bad in [
            "DHHC-1:01:AAAA:".to_string(),
            format!("NVMeTLSkey-1:02:{b64}:"),
            format!("NVMeTLSkey-1:07:{b64}:"),
            format!("NVMeTLSkey-1:01:A{}:", &b64[1..].replace('=', "")),
            "NVMeTLSkey-1:01::".to_string(),
        ] {
            let e = TlsKey::parse(&bad).unwrap_err();
            assert!(!e.contains(&b64), "{e}");
        }
    }

    #[test]
    fn an_identity_that_is_not_one_is_none() {
        for bad in [
            "",
            "NVMe1R01",
            "NVMe1R01 nqn.a nqn.s",
            "NVMe0R01 nqn.a nqn.s digest",
            "NVMe1G01 nqn.a nqn.s digest",
            "NVMe1R03 nqn.a nqn.s digest",
            "NVMe0R01  nqn.s",
        ] {
            assert_eq!(parse_identity(bad), None, "{bad:?}");
        }
    }
}
