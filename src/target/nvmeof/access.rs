//! What each host must prove to this node's NVMe/TCP targets (#822).
//!
//! [`HostAccess`](super::HostAccess) says which hosts a subsystem admits.
//! This says how a host shows it is the one it says: a DH-HMAC-CHAP key, a
//! TLS key, or, for firmware's boot subsystems alone, its NQN. There is one
//! table a node, shared by every listener it has (the forge target and
//! `/serve/v1`'s), so a host with a key cannot find a door that does not
//! ask for it.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, RwLock};

use serde::{Deserialize, Serialize};

use super::auth::DhchapKey;
use super::psk::{parse_identity, TlsKey, TlsPsk};
use super::Subsystem;

/// Which cryptography this deployment may use (`[management]
/// crypto_profile`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CryptoProfile {
    /// TLS 1.3 by PSK with AES-GCM. What protects a capture from a later
    /// quantum computer is the 256-bit random PSK in the key schedule, not
    /// the elliptic-curve exchange.
    #[default]
    Default,
    /// Validated modules only.
    Fips,
    /// SM2/SM3/SM4 only: TLS 1.3 with `TLS_SM4_GCM_SM3` (#874), by a key only
    /// this engine's kind of host holds. The national algorithms, not a
    /// certified product.
    ChinaSm,
}

impl CryptoProfile {
    pub fn as_str(&self) -> &'static str {
        match self {
            CryptoProfile::Default => "default",
            CryptoProfile::Fips => "fips",
            CryptoProfile::ChinaSm => "china-sm",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [Self::Default, Self::Fips, Self::ChinaSm].into_iter().find(|p| p.as_str() == s)
    }

    /// Why NVMe/TCP may not run under this profile; `None` when it may. The
    /// owner's decision on #822: no conforming transport, no attach.
    pub fn refuses_nvme(&self) -> Option<&'static str> {
        match self {
            CryptoProfile::Default => None,
            CryptoProfile::Fips => Some(
                "crypto_profile \"fips\": this engine's NVMe/TCP TLS is not a validated module, \
                 so NVMe/TCP is refused (#822)",
            ),
            CryptoProfile::ChinaSm => None,
        }
    }

    /// Whether every connection is TLS whatever the node's settings say, a
    /// machine's firmware included, and TLS is all the proof there is:
    /// DH-HMAC-CHAP has no hash this profile may use.
    pub fn tls_only(&self) -> bool {
        matches!(self, CryptoProfile::ChinaSm)
    }

    /// Why DH-HMAC-CHAP may not be used; `None` when it may.
    pub fn refuses_dhchap(&self) -> Option<&'static str> {
        self.tls_only().then_some(
            "crypto_profile \"china-sm\": DH-HMAC-CHAP is defined for SHA-2 alone; \
             a host proves itself with its TLS key (#874)",
        )
    }

    /// Why a volume may not be served to a machine's firmware; `None` when it
    /// may.
    pub fn refuses_firmware(&self) -> Option<&'static str> {
        self.tls_only().then_some(
            "crypto_profile \"china-sm\": every host needs a TLS key, and firmware can hold none, \
             so nothing boots over NVMe/TCP (#874)",
        )
    }

    /// A fresh TLS key of the kind this profile uses.
    pub fn new_tls_key(&self) -> TlsKey {
        if self.tls_only() { TlsKey::generate_sm() } else { TlsKey::generate() }
    }

    /// Whether this profile uses keys of `key`'s kind.
    pub fn takes(&self, key: &TlsKey) -> bool {
        key.is_sm() == self.tls_only()
    }

    /// Whether this side may open a connection with `tls`.
    pub fn check_initiator(&self, tls: Option<&TlsKey>) -> Result<(), String> {
        if let Some(why) = self.refuses_nvme() {
            return Err(why.to_string());
        }
        match tls {
            None if self.tls_only() => Err(format!(
                "crypto_profile \"{}\": NVMe/TCP needs a TLS key, and none was given (#874)",
                self.as_str()
            )),
            Some(k) if !self.takes(k) => Err(format!(
                "crypto_profile \"{}\": the TLS key given is for {} (#874)",
                self.as_str(),
                if k.is_sm() { "china-sm alone" } else { "AES-GCM" }
            )),
            _ => Ok(()),
        }
    }
}

/// The profile this process's initiators follow, set once from the
/// configuration, before the first of them connects (a later one is ignored); `STORMBLOCK_CRYPTO_PROFILE` where there is none (the
/// initramfs).
static INITIATOR_PROFILE: std::sync::OnceLock<CryptoProfile> = std::sync::OnceLock::new();

pub fn set_initiator_profile(p: CryptoProfile) {
    let _ = INITIATOR_PROFILE.set(p);
}

pub fn initiator_profile() -> CryptoProfile {
    *INITIATOR_PROFILE.get_or_init(|| match std::env::var("STORMBLOCK_CRYPTO_PROFILE") {
        // A word that is not a profile is not taken for the open one.
        Ok(v) if !v.trim().is_empty() => CryptoProfile::parse(v.trim()).unwrap_or(CryptoProfile::Fips),
        _ => CryptoProfile::Default,
    })
}

/// What one host proves itself with.
#[derive(Debug, Clone, Default)]
pub struct Credential {
    pub dhchap: Option<DhchapKey>,
    /// With one, the host is refused in the clear.
    pub tls: Option<TlsKey>,
}

/// What every host but firmware must do.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rules {
    pub require_dhchap: bool,
    pub require_tls: bool,
    pub profile: CryptoProfile,
}

/// A host that connected without proof or in the clear, though it may have
/// to one day: who `require_dhchap` and `require_tls` would shut out.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Bare {
    pub host_nqn: String,
    /// Connects without DH-HMAC-CHAP, and without TLS.
    pub unproved: u64,
    pub in_the_clear: u64,
    /// The last of either, in seconds since 1970.
    pub last: u64,
}

/// How many hosts are remembered: the NQN is a stranger's word.
const MAX_BARE: usize = 1024;

/// A node's table of credentials and rules.
#[derive(Default)]
pub struct Credentials {
    hosts: RwLock<HashMap<String, Credential>>,
    rules: RwLock<Rules>,
    bare: Mutex<BTreeMap<String, Bare>>,
}

/// Why a Connect is refused, for the log.
pub type Refused = String;

impl Credentials {
    pub fn rules(&self) -> Rules {
        *self.rules.read().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_rules(&self, r: Rules) {
        *self.rules.write().unwrap_or_else(|e| e.into_inner()) = r;
    }

    pub fn set(&self, host_nqn: &str, c: Credential) {
        self.hosts.write().unwrap_or_else(|e| e.into_inner()).insert(host_nqn.to_string(), c);
    }

    pub fn remove(&self, host_nqn: &str) {
        self.hosts.write().unwrap_or_else(|e| e.into_inner()).remove(host_nqn);
    }

    pub fn get(&self, host_nqn: &str) -> Option<Credential> {
        self.hosts.read().unwrap_or_else(|e| e.into_inner()).get(host_nqn).cloned()
    }

    /// Whether this host may not connect in the clear.
    pub fn needs_tls(&self, host_nqn: &str) -> bool {
        let r = self.rules();
        r.require_tls || r.profile.tls_only() || self.get(host_nqn).is_some_and(|c| c.tls.is_some())
    }

    /// The PSK an identity names, and the (host, subsystem) it is for.
    pub fn psk(&self, identity: &str) -> Option<((String, String), TlsPsk)> {
        let (host, sub) = parse_identity(identity)?;
        // A key kept from before the profile changed is not one of its.
        let key = self.get(host)?.tls.filter(|k| self.rules().profile.takes(k))?;
        let psk = key.psk_named(identity, host, sub)?;
        Some(((host.to_string(), sub.to_string()), psk))
    }

    /// What `host_nqn` must still prove on `sub` (`None`: discovery), its
    /// subsystem's list having let it in: the key to authenticate with, or
    /// nothing more. `over_tls`: the connection is TLS, by this host's key.
    pub fn admit(
        &self,
        sub: Option<&Subsystem>,
        host_nqn: &str,
        given: Option<DhchapKey>,
        over_tls: bool,
    ) -> Result<Option<DhchapKey>, Refused> {
        let rules = self.rules();
        // TLS or nothing, firmware's subsystem and discovery too, and the
        // PSK is the whole proof.
        if rules.profile.tls_only() {
            if !over_tls {
                return Err(format!(
                    "host '{host_nqn}' connected in the clear, and crypto_profile \"{}\" takes TLS alone",
                    rules.profile.as_str()
                ));
            }
            return match rules.profile.refuses_dhchap() {
                Some(why) if rules.require_dhchap && sub.is_some() => {
                    Err(format!("this node requires DH-HMAC-CHAP, which it may not use: {why}"))
                }
                _ => Ok(None),
            };
        }
        // Firmware holds no secret: its boot subsystem goes by its NQN, and
        // this is the one place that does.
        if sub.is_some_and(|s| s.is_boot()) {
            return Ok(None);
        }
        let cred = self.get(host_nqn).unwrap_or_default();
        if !over_tls && (rules.require_tls || cred.tls.is_some()) {
            return Err(format!(
                "host '{host_nqn}' connected in the clear, and {} TLS",
                if cred.tls.is_some() { "it has a key for" } else { "this node requires" }
            ));
        }
        // The PSK named this host and was proved, and discovery has nothing
        // but names to give. nvme-cli never sends a discovery controller its
        // secret (libnvme's build_options), so asking for it too would leave
        // a Linux host with no way in.
        if sub.is_none() && over_tls {
            return Ok(None);
        }
        let key = cred.dhchap.or(given);
        // Discovery with nothing proved goes on, and is shown firmware's
        // subsystems alone (`shows`).
        if key.is_none() && rules.require_dhchap && sub.is_some() {
            return Err(format!("host '{host_nqn}' has no DH-HMAC-CHAP key, and this node requires one"));
        }
        if sub.is_some() && (key.is_none() || !over_tls) {
            self.note_bare(host_nqn, key.is_none(), !over_tls);
        }
        Ok(key)
    }

    /// Whether the discovery log shows `sub`, which admits this host, to a
    /// host that proved who it is (`proved`) or only said so.
    pub fn shows(&self, sub: &Subsystem, proved: bool) -> bool {
        proved || sub.is_boot() || !self.rules().require_dhchap
    }

    fn note_bare(&self, host_nqn: &str, unproved: bool, clear: bool) {
        for (is, what) in [(unproved, "no_dhchap"), (clear, "no_tls")] {
            if is {
                metrics::counter!("stormblock_nvmeof_unprotected_connects_total", "why" => what).increment(1);
            }
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut bare = self.bare.lock().unwrap_or_else(|e| e.into_inner());
        if bare.len() >= MAX_BARE && !bare.contains_key(host_nqn) {
            let oldest = bare.values().min_by_key(|b| b.last).map(|b| b.host_nqn.clone());
            if let Some(o) = oldest {
                bare.remove(&o);
            }
        }
        let b = bare.entry(host_nqn.to_string()).or_insert_with(|| {
            tracing::warn!(
                "NVMe-oF: host '{host_nqn}' connected {}: refused once this node requires it (#822)",
                match (unproved, clear) {
                    (true, true) => "with no DH-HMAC-CHAP key and no TLS",
                    (true, false) => "with no DH-HMAC-CHAP key",
                    _ => "with no TLS",
                }
            );
            Bare { host_nqn: host_nqn.to_string(), unproved: 0, in_the_clear: 0, last: 0 }
        });
        b.unproved += unproved as u64;
        b.in_the_clear += clear as u64;
        b.last = now;
    }

    /// Every host that connected without proof or in the clear since start.
    pub fn bare(&self) -> Vec<Bare> {
        self.bare.lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::target::nvmeof::HostAccess;

    #[test]
    fn a_profile_with_no_conforming_transport_refuses() {
        assert!(CryptoProfile::Fips.refuses_nvme().unwrap().contains("fips"));
        for p in [CryptoProfile::Default, CryptoProfile::ChinaSm] {
            assert!(p.refuses_nvme().is_none());
        }
        for p in [CryptoProfile::Default, CryptoProfile::Fips, CryptoProfile::ChinaSm] {
            assert_eq!(CryptoProfile::parse(p.as_str()), Some(p));
        }
        assert_eq!(CryptoProfile::parse("none"), None);
    }

    #[test]
    fn china_sm_is_its_own_keys_over_tls_and_nothing_else() {
        let (p, sm, aes) = (CryptoProfile::ChinaSm, TlsKey::generate_sm(), TlsKey::generate());
        assert!(p.check_initiator(Some(&sm)).is_ok());
        assert!(p.check_initiator(Some(&aes)).is_err() && p.check_initiator(None).is_err());
        let d = CryptoProfile::Default;
        assert!(d.check_initiator(Some(&aes)).is_ok() && d.check_initiator(None).is_ok());
        assert!(d.check_initiator(Some(&sm)).is_err());
        assert!(CryptoProfile::Fips.check_initiator(Some(&aes)).is_err());
        assert!(p.new_tls_key().is_sm() && !d.new_tls_key().is_sm());

        let c = Credentials::default();
        let sub = Subsystem::new("nqn.s".into(), HostAccess::none());
        let boot = Subsystem::new("nqn.b".into(), HostAccess::none());
        boot.set_boot(true);
        c.set("nqn.h", Credential { dhchap: Some(DhchapKey::generate()), tls: Some(sm.clone()) });
        let id = |k: &TlsKey| k.psk("nqn.h", "nqn.s").unwrap().identity;
        assert!(c.psk(&id(&sm)).is_none(), "not under the default profile");
        c.set_rules(Rules { profile: p, ..Default::default() });
        assert!(c.psk(&id(&sm)).is_some());
        assert!(c.needs_tls("nqn.other"));
        // In the clear: nobody, firmware and discovery included.
        for s in [Some(&sub), Some(&boot), None] {
            assert!(c.admit(s, "nqn.h", None, false).is_err());
            assert_eq!(c.admit(s, "nqn.h", Some(DhchapKey::generate()), true).unwrap(), None, "no SHA-2 proof");
        }
        // A key from before the profile changed opens nothing.
        c.set("nqn.h", Credential { dhchap: None, tls: Some(aes.clone()) });
        assert!(c.psk(&id(&aes)).is_none());
        // A rule that cannot be met lets nobody in.
        c.set_rules(Rules { profile: p, require_dhchap: true, require_tls: true });
        assert!(c.admit(Some(&sub), "nqn.h", None, true).is_err());
    }

    #[test]
    fn firmware_alone_goes_by_its_name() {
        let c = Credentials::default();
        let sub = Subsystem::new("nqn.s".into(), HostAccess::none());
        let boot = Subsystem::new("nqn.b".into(), HostAccess::none());
        boot.set_boot(true);

        // Nothing required, nothing held: in, and remembered.
        assert!(c.admit(Some(&sub), "nqn.h", None, false).unwrap().is_none());
        assert_eq!(c.bare().len(), 1);
        assert!(c.shows(&sub, false));

        // A key held is a key asked for, on discovery too.
        let key = DhchapKey::generate();
        c.set("nqn.h", Credential { dhchap: Some(key.clone()), tls: None });
        assert_eq!(c.admit(Some(&sub), "nqn.h", None, false).unwrap(), Some(key.clone()));
        assert_eq!(c.admit(None, "nqn.h", None, false).unwrap(), Some(key.clone()));

        // A TLS key held: never in the clear.
        c.set("nqn.h", Credential { dhchap: Some(key.clone()), tls: Some(TlsKey::generate()) });
        assert!(c.admit(Some(&sub), "nqn.h", None, false).is_err());
        assert!(c.admit(None, "nqn.h", None, false).is_err());
        assert_eq!(c.admit(Some(&sub), "nqn.h", None, true).unwrap(), Some(key));

        // Required of everyone: a host with no key is out, except to boot.
        c.set_rules(Rules { require_dhchap: true, ..Default::default() });
        assert!(c.admit(Some(&sub), "nqn.other", None, false).is_err());
        assert!(c.admit(Some(&boot), "nqn.other", None, false).unwrap().is_none());
        assert!(c.admit(None, "nqn.other", None, false).unwrap().is_none());
        assert!(!c.shows(&sub, false) && c.shows(&boot, false) && c.shows(&sub, true));
    }
}
