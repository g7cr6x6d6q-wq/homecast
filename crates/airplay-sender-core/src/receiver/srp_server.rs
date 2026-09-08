//! SRP-6a **server** for HAP accessory pair-setup (mirrors airplay-crypto client).

use num_bigint::{BigUint, RandBigInt};
use rand::rngs::OsRng;
use sha2::{Digest, Sha512};
use subtle::ConstantTimeEq;

const N_BYTES: usize = 384;
const RFC5054_N_3072: &str = concat!(
    "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E08",
    "8A67CC74020BBEA63B139B22514A08798E3404DDEF9519B3CD3A431B",
    "302B0A6DF25F14374FE1356D6D51C245E485B576625E7EC6F44C42E9",
    "A637ED6B0BFF5CB6F406B7EDEE386BFB5A899FA5AE9F24117C4B1FE6",
    "49286651ECE45B3DC2007CB8A163BF0598DA48361C55D39A69163FA8",
    "FD24CF5F83655D23DCA3AD961C62F356208552BB9ED529077096966D",
    "670C354E4ABC9804F1746C08CA18217C32905E462E36CE3BE39E772C",
    "180E86039B2783A2EC07A28FB5C55DF06F4C52C9DE2BCBF695581718",
    "3995497CEA956AE515D2261898FA051015728E5A8AAAC42DAD33170D",
    "04507A33A85521ABDF1CBA64ECFB850458DBEF0A8AEA71575D060C7D",
    "B3970F85A6E1E4C7ABF5AE8CDB0933D71E8C94E04A25619DCEE3D226",
    "1AD2EE6BF12FFA06D98A0864D87602733EC86A64521F2B18177B200C",
    "BBE117577A615D6C770988C0BAD946E208E24FA074E5AB3143DB5BFC",
    "E0FD108E4B82D120A93AD2CAFFFFFFFFFFFFFFFF"
);

struct Params {
    n: BigUint,
    g: BigUint,
}

impl Params {
    fn new() -> Self {
        let n = BigUint::parse_bytes(RFC5054_N_3072.as_bytes(), 16).expect("N");
        Self {
            n,
            g: BigUint::from(5u32),
        }
    }
}

/// Accessory SRP session for one pair-setup.
pub struct SrpServer {
    params: Params,
    identity: Vec<u8>,
    salt: [u8; 16],
    private_b: BigUint,
    public_b: BigUint,
    verifier: BigUint,
    /// After M3: shared secret K (SHA-512 of S).
    shared_secret: Option<Vec<u8>>,
}

impl SrpServer {
    /// Create server for identity "Pair-Setup" and PIN password.
    pub fn new(identity: &[u8], password: &[u8]) -> Self {
        let params = Params::new();
        let mut salt = [0u8; 16];
        use rand::RngCore;
        OsRng.fill_bytes(&mut salt);

        let x = compute_x(&salt, identity, password);
        let verifier = params.g.modpow(&x, &params.n);

        let b = OsRng.gen_biguint(256);
        let k = compute_k(&params);
        // B = k*v + g^b  (mod N)
        let g_b = params.g.modpow(&b, &params.n);
        let public_b = (&k * &verifier + &g_b) % &params.n;

        let _ = password; // used only via compute_x above
        Self {
            params,
            identity: identity.to_vec(),
            salt,
            private_b: b,
            public_b,
            verifier,
            shared_secret: None,
        }
    }

    pub fn salt(&self) -> [u8; 16] {
        self.salt
    }

    pub fn public_key(&self) -> Vec<u8> {
        pad_to_n(&self.public_b)
    }

    /// Process client A + M1; returns server M2 proof on success.
    pub fn process_client_proof(
        &mut self,
        client_public_a: &[u8],
        client_proof_m1: &[u8],
    ) -> Result<Vec<u8>, String> {
        let a = BigUint::from_bytes_be(client_public_a);
        if &a % &self.params.n == BigUint::ZERO {
            return Err("invalid client public key A".into());
        }

        let u = compute_u(&a, &self.public_b);
        if u == BigUint::ZERO {
            return Err("invalid u".into());
        }

        // S = (A * v^u)^b mod N
        let v_u = self.verifier.modpow(&u, &self.params.n);
        let base = (&a * &v_u) % &self.params.n;
        let s = base.modpow(&self.private_b, &self.params.n);
        let s_pad = pad_to_n(&s);

        let mut hasher = Sha512::new();
        hasher.update(&s_pad);
        let shared_secret = hasher.finalize().to_vec();

        let expected_m1 = compute_m1(
            &self.params,
            &self.identity,
            &self.salt,
            &a,
            &self.public_b,
            &shared_secret,
        );

        if !bool::from(client_proof_m1.ct_eq(&expected_m1)) {
            return Err("client proof M1 verification failed (wrong PIN?)".into());
        }

        // M2 = H(PAD(A) || M1 || K)
        let a_pad = pad_to_n(&a);
        let mut hasher = Sha512::new();
        hasher.update(&a_pad);
        hasher.update(client_proof_m1);
        hasher.update(&shared_secret);
        let m2 = hasher.finalize().to_vec();

        self.shared_secret = Some(shared_secret);
        Ok(m2)
    }

    pub fn shared_secret(&self) -> Option<&[u8]> {
        self.shared_secret.as_deref()
    }
}

fn pad_to_n(value: &BigUint) -> Vec<u8> {
    let bytes = value.to_bytes_be();
    if bytes.len() >= N_BYTES {
        bytes[bytes.len() - N_BYTES..].to_vec()
    } else {
        let mut padded = vec![0u8; N_BYTES - bytes.len()];
        padded.extend_from_slice(&bytes);
        padded
    }
}

fn compute_k(params: &Params) -> BigUint {
    let n_bytes = pad_to_n(&params.n);
    let g_bytes = pad_to_n(&params.g);
    let mut hasher = Sha512::new();
    hasher.update(&n_bytes);
    hasher.update(&g_bytes);
    BigUint::from_bytes_be(&hasher.finalize())
}

fn compute_u(a: &BigUint, b: &BigUint) -> BigUint {
    let mut hasher = Sha512::new();
    hasher.update(&pad_to_n(a));
    hasher.update(&pad_to_n(b));
    BigUint::from_bytes_be(&hasher.finalize())
}

fn compute_x(salt: &[u8], identity: &[u8], password: &[u8]) -> BigUint {
    let mut hasher = Sha512::new();
    hasher.update(identity);
    hasher.update(b":");
    hasher.update(password);
    let inner = hasher.finalize();
    let mut hasher = Sha512::new();
    hasher.update(salt);
    hasher.update(&inner);
    BigUint::from_bytes_be(&hasher.finalize())
}

fn compute_m1(
    params: &Params,
    identity: &[u8],
    salt: &[u8],
    a: &BigUint,
    b: &BigUint,
    k: &[u8],
) -> Vec<u8> {
    let n_bytes = pad_to_n(&params.n);
    let mut hasher = Sha512::new();
    hasher.update(&n_bytes);
    let h_n = hasher.finalize();

    let g_bytes = params.g.to_bytes_be();
    let mut hasher = Sha512::new();
    hasher.update(&g_bytes);
    let h_g = hasher.finalize();

    let mut xor_result = [0u8; 64];
    for i in 0..64 {
        xor_result[i] = h_n[i] ^ h_g[i];
    }

    let mut hasher = Sha512::new();
    hasher.update(identity);
    let h_i = hasher.finalize();

    let mut hasher = Sha512::new();
    hasher.update(&xor_result);
    hasher.update(&h_i);
    hasher.update(salt);
    hasher.update(&pad_to_n(a));
    hasher.update(&pad_to_n(b));
    hasher.update(k);
    hasher.finalize().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use airplay_crypto::srp::{SrpChallenge, SrpClient};

    #[test]
    fn server_client_roundtrip() {
        let pin = b"3939";
        let id = b"Pair-Setup";
        let mut server = SrpServer::new(id, pin);
        let client = SrpClient::new(id, pin);

        let challenge = SrpChallenge {
            salt: server.salt(),
            server_public_key: server.public_key(),
        };
        let proof = client.process_challenge(&challenge).expect("client challenge");
        let m2 = server
            .process_client_proof(&client.public_key(), &proof.client_proof)
            .expect("server proof");
        assert!(client.verify_server_proof(&m2, &proof.expected_server_proof));
        assert_eq!(
            server.shared_secret().unwrap(),
            proof.shared_secret.as_slice()
        );
    }
}
