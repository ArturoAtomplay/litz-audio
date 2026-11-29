//! SPAKE2 over edwards25519 exactly as BoringSSL computes it, which adbd uses
//! to pair: the same M and N points, scalars, transcript and key.
use curve25519_dalek::edwards::{CompressedEdwardsY, EdwardsPoint};
use curve25519_dalek::scalar::Scalar;
use ring::digest::{Context, SHA512, digest};

/// BoringSSL's M and N, hashed onto the curve from fixed seeds.
const M: [u8; 32] = [
    0x5a, 0xda, 0x7e, 0x4b, 0xf6, 0xdd, 0xd9, 0xad, 0xb6, 0x62, 0x6d, 0x32, 0x13, 0x1c, 0x6b, 0x5c,
    0x51, 0xa1, 0xe3, 0x47, 0xa3, 0x47, 0x8f, 0x53, 0xcf, 0xcf, 0x44, 0x1b, 0x88, 0xee, 0xd1, 0x2e,
];
const N: [u8; 32] = [
    0x10, 0xe3, 0xdf, 0x0a, 0xe3, 0x7d, 0x8e, 0x7a, 0x99, 0xb5, 0xfe, 0x74, 0xb4, 0x46, 0x72, 0x10,
    0x3d, 0xbd, 0xdc, 0xbd, 0x06, 0xaf, 0x68, 0x0d, 0x71, 0x32, 0x9a, 0x11, 0x69, 0x3b, 0xc7, 0x78,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Alice,
    // adbd is the only server; the tests play it to check the client.
    #[cfg_attr(not(test), expect(dead_code))]
    Bob,
}

/// One side of an exchange, holding its secret until it meets the peer's message.
pub struct Spake2 {
    role: Role,
    my_name: Vec<u8>,
    their_name: Vec<u8>,
    /// The ephemeral scalar; BoringSSL multiplies it by eight before use.
    private: Scalar,
    /// The password scalar divided by eight, as the mask's prime-order part needs.
    password: Scalar,
    password_hash: [u8; 64],
    message: [u8; 32],
}

impl Spake2 {
    /// Starts an exchange; [`Self::message`] is what to send the peer.
    pub fn new(role: Role, my_name: &[u8], their_name: &[u8], password: &[u8]) -> Self {
        let mut random = [0; 64];
        getrandom::fill(&mut random).expect("the system random source");
        let private = Scalar::from_bytes_mod_order_wide(&random);
        let password_hash: [u8; 64] = digest(&SHA512, password)
            .as_ref()
            .try_into()
            .expect("SHA-512 output");
        // BoringSSL adds multiples of the group order to the reduced password
        // hash until it is a multiple of eight, which leaves only the prime-order
        // part of M or N in the mask: the hash times M's prime-order part.
        let password = Scalar::from_bytes_mod_order_wide(&password_hash) * eight().invert();
        let mine = match role {
            Role::Alice => M,
            Role::Bob => N,
        };
        let public = EdwardsPoint::mul_base(&(private * eight())) + mask(&mine, &password);
        Self {
            role,
            my_name: my_name.to_vec(),
            their_name: their_name.to_vec(),
            private,
            password,
            password_hash,
            message: public.compress().to_bytes(),
        }
    }

    pub fn message(&self) -> [u8; 32] {
        self.message
    }

    /// The 64-byte shared key, or `None` when the peer's message is no point.
    /// A wrong password still yields a key, just not the peer's.
    pub fn finish(self, theirs: &[u8; 32]) -> Option<[u8; 64]> {
        let peer = CompressedEdwardsY(*theirs).decompress()?;
        let their_mask = match self.role {
            Role::Alice => N,
            Role::Bob => M,
        };
        let unmasked = peer - mask(&their_mask, &self.password);
        // Eight times the ephemeral scalar also clears any small-order part.
        let shared = (unmasked.mul_by_cofactor() * self.private).compress();
        let mut hash = Context::new(&SHA512);
        let mut add = |data: &[u8]| {
            hash.update(&(data.len() as u64).to_le_bytes());
            hash.update(data);
        };
        match self.role {
            Role::Alice => {
                add(&self.my_name);
                add(&self.their_name);
                add(&self.message);
                add(theirs);
            }
            Role::Bob => {
                add(&self.their_name);
                add(&self.my_name);
                add(theirs);
                add(&self.message);
            }
        }
        add(shared.as_bytes());
        add(&self.password_hash);
        Some(hash.finish().as_ref().try_into().expect("SHA-512 output"))
    }
}

fn eight() -> Scalar {
    Scalar::from(8u8)
}

/// `password` times eight times `point`: the prime-order part of the mask.
fn mask(point: &[u8; 32], password: &Scalar) -> EdwardsPoint {
    let point = CompressedEdwardsY(*point)
        .decompress()
        .expect("M and N are curve points");
    point.mul_by_cofactor() * password
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIENT: &[u8] = b"adb pair client\0";
    const SERVER: &[u8] = b"adb pair server\0";

    /// BoringSSL derives M and N by hashing a seed with SHA-256 until the
    /// digest decodes as a point.
    fn derived(seed: &str) -> [u8; 32] {
        let mut candidate: [u8; 32] = digest(&ring::digest::SHA256, seed.as_bytes())
            .as_ref()
            .try_into()
            .unwrap();
        while CompressedEdwardsY(candidate).decompress().is_none() {
            candidate = digest(&ring::digest::SHA256, &candidate)
                .as_ref()
                .try_into()
                .unwrap();
        }
        candidate
    }

    #[test]
    fn m_and_n_come_from_boringssls_seeds() {
        assert_eq!(derived("edwards25519 point generation seed (M)"), M);
        assert_eq!(derived("edwards25519 point generation seed (N)"), N);
    }

    #[test]
    fn both_sides_agree_on_the_key_with_the_same_password() {
        let alice = Spake2::new(Role::Alice, CLIENT, SERVER, b"123456");
        let bob = Spake2::new(Role::Bob, SERVER, CLIENT, b"123456");
        let (to_bob, to_alice) = (alice.message(), bob.message());
        let alices = alice.finish(&to_alice).unwrap();
        assert_eq!(Some(alices), bob.finish(&to_bob));
    }

    #[test]
    fn a_different_password_gives_a_different_key() {
        let alice = Spake2::new(Role::Alice, CLIENT, SERVER, b"123456");
        let bob = Spake2::new(Role::Bob, SERVER, CLIENT, b"123457");
        let (to_bob, to_alice) = (alice.message(), bob.message());
        assert_ne!(alice.finish(&to_alice), bob.finish(&to_bob));
    }

    #[test]
    fn a_message_that_is_no_point_is_refused() {
        let alice = Spake2::new(Role::Alice, CLIENT, SERVER, b"123456");
        let mut no_point = [0; 32];
        no_point[0] = 2;
        while CompressedEdwardsY(no_point).decompress().is_some() {
            no_point[0] += 1;
        }
        assert_eq!(alice.finish(&no_point), None);
    }
}
