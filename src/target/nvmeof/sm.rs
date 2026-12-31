//! The SM primitives `TLS_SM4_GCM_SM3` needs beside SM3 (#874, RFC 8998):
//! SM4-GCM and the curveSM2 key exchange, on RustCrypto's `sm4`, `aes-gcm`
//! and `sm2`. SM3 is [`super::psk`]'s.
//!
//! These are the national algorithms, not a certified product, and nothing
//! may call them one. `sm4` looks its S-box up in a table, so its timing
//! depends on the data to whoever shares this CPU's cache.

use aes_gcm::aead::consts::U12;
use aes_gcm::{AeadInOut, AesGcm, KeyInit};
use elliptic_curve::ecdh::EphemeralSecret;
use elliptic_curve::sec1::ToSec1Point;
use elliptic_curve::Generate;
use sm2::{PublicKey, Sm2};

pub const KEY_LEN: usize = 16;
pub const TAG_LEN: usize = 16;
/// An uncompressed point: 4, x, y.
const POINT_LEN: usize = 65;

/// SM4-GCM with a 96-bit nonce.
pub struct Sm4Gcm(AesGcm<sm4::Sm4, U12>);

impl Sm4Gcm {
    pub fn new(key: &[u8; KEY_LEN]) -> Self {
        Sm4Gcm(AesGcm::new(&(*key).into()))
    }

    /// Encrypt in place; the tag. `None` only for more than GCM's 64 GiB.
    pub fn seal(&self, nonce: [u8; 12], aad: &[u8], data: &mut [u8]) -> Option<[u8; TAG_LEN]> {
        self.0.encrypt_inout_detached(&nonce.into(), aad, data.into()).ok().map(Into::into)
    }

    /// Decrypt `data`, which ends with its tag, in place; the plaintext, or
    /// `None` when it is not authentic.
    pub fn open<'a>(&self, nonce: [u8; 12], aad: &[u8], data: &'a mut [u8]) -> Option<&'a mut [u8]> {
        let at = data.len().checked_sub(TAG_LEN)?;
        let (body, tag) = data.split_at_mut(at);
        let tag: [u8; TAG_LEN] = (&*tag).try_into().ok()?;
        self.0.decrypt_inout_detached(&nonce.into(), aad, (&mut *body).into(), &tag.into()).ok()?;
        Some(body)
    }
}

/// One side's ephemeral key on curveSM2.
pub struct Exchange(EphemeralSecret<Sm2>);

impl Exchange {
    /// A fresh key, from the system's random generator.
    pub fn generate() -> std::io::Result<Self> {
        EphemeralSecret::try_generate().map(Exchange).map_err(|_| std::io::Error::other("no randomness"))
    }

    /// The point to send, uncompressed.
    pub fn public(&self) -> Vec<u8> {
        self.0.public_key().to_sec1_point(false).as_bytes().to_vec()
    }

    /// The shared secret: the x coordinate (RFC 8446 §7.4.2). `None` unless
    /// `peer` is an uncompressed point of the curve other than infinity.
    pub fn agree(self, peer: &[u8]) -> Option<Vec<u8>> {
        if peer.len() != POINT_LEN || peer[0] != 4 {
            return None;
        }
        let peer = PublicKey::from_sec1_bytes(peer).ok()?;
        Some(self.0.diffie_hellman(&peer).raw_secret_bytes().to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 8998, appendix A.1.
    #[test]
    fn sm4_gcm_is_rfc_8998s() {
        let hex = |s: &str| hex::decode(s).unwrap();
        let key: [u8; 16] = hex("0123456789ABCDEFFEDCBA9876543210").try_into().unwrap();
        let iv: [u8; 12] = hex("00001234567800000000ABCD").try_into().unwrap();
        let aad = hex("FEEDFACEDEADBEEFFEEDFACEDEADBEEFABADDAD2");
        let plain = hex(concat!(
            "AAAAAAAAAAAAAAAABBBBBBBBBBBBBBBBCCCCCCCCCCCCCCCCDDDDDDDDDDDDDDDD",
            "EEEEEEEEEEEEEEEEFFFFFFFFFFFFFFFFEEEEEEEEEEEEEEEEAAAAAAAAAAAAAAAA"
        ));
        let c = Sm4Gcm::new(&key);
        let mut data = plain.clone();
        let tag = c.seal(iv, &aad, &mut data).unwrap();
        assert_eq!(
            data,
            hex(concat!(
                "17F399F08C67D5EE19D0DC9969C4BB7D5FD46FD3756489069157B282BB200735",
                "D82710CA5C22F0CCFA7CBF93D496AC15A56834CBCF98C397B4024A2691233B8D"
            ))
        );
        assert_eq!(tag.to_vec(), hex("83DE3541E4C2B58177E065A9BF7B62EC"));
        data.extend_from_slice(&tag);
        assert_eq!(c.open(iv, &aad, &mut data.clone()).unwrap(), &plain[..]);
        for at in [0, data.len() - 1] {
            let mut bad = data.clone();
            bad[at] ^= 1;
            assert!(c.open(iv, &aad, &mut bad).is_none());
        }
        assert!(c.open(iv, b"other", &mut data).is_none());
        assert!(c.open(iv, &aad, &mut [0; 15]).is_none());
    }

    #[test]
    fn both_sides_agree_and_a_bad_point_is_refused() {
        let (a, b) = (Exchange::generate().unwrap(), Exchange::generate().unwrap());
        let (pa, pb) = (a.public(), b.public());
        assert_eq!((pa.len(), pa[0]), (POINT_LEN, 4));
        let (x, y) = (a.agree(&pb).unwrap(), b.agree(&pa).unwrap());
        assert_eq!(x, y);
        assert_eq!(x.len(), 32);
        let mut off = pa.clone();
        off[64] ^= 1;
        let mut compressed = pa[..33].to_vec();
        compressed[0] = 2 + (pa[64] & 1);
        for bad in [&off[..], &compressed, &[0], &[], &[4; POINT_LEN], &[0; POINT_LEN]] {
            assert!(Exchange::generate().unwrap().agree(bad).is_none(), "{} bytes", bad.len());
        }
    }
}
