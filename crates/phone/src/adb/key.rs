//! The phone's adb key: a 2048-bit RSA key the app generates and keeps
//! encrypted, the public key as adbd stores it, and the self-signed
//! certificate TLS presents for it.
use base64::Engine;
use rcgen::{CertificateParams, KeyPair, PKCS_RSA_SHA256};
use ring::rsa::PublicKeyComponents;
use ring::signature::RsaKeyPair;
use rustls::pki_types::PrivatePkcs8KeyDer;

const WORDS: usize = 64;

/// The key's PKCS#8 form, with what adbd needs from it.
pub struct Key {
    pub pkcs8: Vec<u8>,
    pub certificate: Vec<u8>,
    /// The public key as adbd keeps it, and the name its settings show.
    pub public: String,
}

impl Key {
    /// `None` when `pkcs8` is no 2048-bit RSA key.
    pub fn new(pkcs8: Vec<u8>, name: &str) -> Option<Self> {
        let pair = RsaKeyPair::from_pkcs8(&pkcs8).ok()?;
        let components: PublicKeyComponents<Vec<u8>> = pair.public().into();
        let exponent = components.e.iter().try_fold(0u32, |value, &byte| {
            value.checked_mul(256).map(|v| v | u32::from(byte))
        })?;
        let modulus = components.n.as_slice().try_into().ok()?;
        let public = format!("{} {name}", public_key(modulus, exponent));
        let signing = KeyPair::from_pkcs8_der_and_sign_algo(
            &PrivatePkcs8KeyDer::from(&pkcs8[..]),
            &PKCS_RSA_SHA256,
        )
        .ok()?;
        let certificate = CertificateParams::default()
            .self_signed(&signing)
            .ok()?
            .der()
            .to_vec();
        Some(Self {
            pkcs8,
            certificate,
            public,
        })
    }
}

/// A 2048-bit RSA public key as Android's `RSAPublicKey` in base64: the
/// modulus length in words, -1/n mod 2³², then the modulus, R² mod n and the
/// exponent, all little-endian.
fn public_key(modulus: &[u8; WORDS * 4], exponent: u32) -> String {
    let mut n = [0u32; WORDS];
    for (word, bytes) in n.iter_mut().zip(modulus.rchunks_exact(4)) {
        *word = u32::from_be_bytes(bytes.try_into().expect("four bytes"));
    }
    // Newton's iteration doubles the correct low bits each step: 1, 2, 4, ... 32.
    let mut inverse = n[0];
    for _ in 0..5 {
        inverse = inverse.wrapping_mul(2u32.wrapping_sub(n[0].wrapping_mul(inverse)));
    }
    let mut encoded = Vec::with_capacity(8 + 2 * WORDS * 4 + 4);
    encoded.extend((WORDS as u32).to_le_bytes());
    encoded.extend(inverse.wrapping_neg().to_le_bytes());
    encoded.extend(n.iter().flat_map(|word| word.to_le_bytes()));
    encoded.extend(r_squared(&n).iter().flat_map(|word| word.to_le_bytes()));
    encoded.extend(exponent.to_le_bytes());
    base64::engine::general_purpose::STANDARD.encode(encoded)
}

/// 2⁴⁰⁹⁶ mod `n`, by doubling one 4096 times and reducing as it goes.
fn r_squared(n: &[u32; WORDS]) -> [u32; WORDS] {
    let mut r = [0u32; WORDS];
    r[0] = 1;
    for _ in 0..WORDS * 32 * 2 {
        let mut carry = 0;
        for word in &mut r {
            let next = *word >> 31;
            *word = (*word << 1) | carry;
            carry = next;
        }
        // r was below n, so 2r is below 2n and one subtraction reduces it.
        if carry == 1 || !less(&r, n) {
            let mut borrow = false;
            for (word, &m) in r.iter_mut().zip(n) {
                let (difference, under) = word.overflowing_sub(m);
                let (difference, under_again) = difference.overflowing_sub(u32::from(borrow));
                *word = difference;
                borrow = under || under_again;
            }
        }
    }
    r
}

fn less(a: &[u32; WORDS], b: &[u32; WORDS]) -> bool {
    a.iter().rev().cmp(b.iter().rev()).is_lt()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A key `adb pubkey` encoded; only its public half is kept here.
    const MODULUS: &str = include_str!("testdata/modulus.hex");
    const ENCODED: &str = include_str!("testdata/adb-pubkey.txt");

    #[test]
    fn the_public_key_matches_what_adb_writes() {
        let hex = MODULUS.trim();
        let modulus: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        let expected = ENCODED.split(' ').next().unwrap();
        assert_eq!(public_key(&modulus.try_into().unwrap(), 65537), expected);
    }
}
