//! Integration tests for opt-in MQTT over TLS (`mqtt-tls`), including ephemeral RSA-2048 CA +
//! leaf certificates negotiated over a TLS 1.2-only broker.
//!
//! References:
//! - RFC 5246 (TLS 1.2) and RFC 8446 (TLS 1.3)
//! - RFC 3447 (PKCS #1 RSA) and RFC 5958 (PKCS #8 `PrivateKeyInfo`)
//! - OASIS MQTT 3.1.1

use std::sync::Arc;
use std::time::Duration;

use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, PKCS_RSA_SHA256, SanType,
};
use rustls::ServerConfig;
use rustls_pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tempfile::TempDir;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio_rustls::TlsAcceptor;

use tethercam::config::Secret;
use tethercam::detect::{MqttClient, MqttConfig, MqttTlsConfig, MqttTlsConnector};

// --- Ephemeral pure-Rust RSA-2048 key generator (no committed private keys) ---

const RSA_E: u64 = 65_537;
const SMALL_PRIMES: [u64; 53] = [
    3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37, 41, 43, 47, 53, 59, 61, 67, 71, 73, 79, 83, 89, 97,
    101, 103, 107, 109, 113, 127, 131, 137, 139, 149, 151, 157, 163, 167, 173, 179, 181, 191, 193,
    197, 199, 211, 223, 227, 229, 233, 239, 241, 251,
];

fn split_u128(v: u128) -> (u64, u64) {
    let lo = u64::try_from(v & u128::from(u64::MAX)).unwrap();
    let hi = u64::try_from(v >> 64).unwrap();
    (lo, hi)
}

/// Arbitrary-precision non-negative integer in little-endian base `2^64`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct BigUint(Vec<u64>);

impl BigUint {
    fn from_u64(v: u64) -> Self {
        if v == 0 {
            Self(Vec::new())
        } else {
            Self(vec![v])
        }
    }

    fn from_limbs(mut limbs: Vec<u64>) -> Self {
        while limbs.last() == Some(&0) {
            limbs.pop();
        }
        Self(limbs)
    }

    fn is_zero(&self) -> bool {
        self.0.is_empty()
    }

    fn cmp_val(&self, other: &Self) -> std::cmp::Ordering {
        self.0.len().cmp(&other.0.len()).then_with(|| {
            for (a, b) in self.0.iter().rev().zip(other.0.iter().rev()) {
                let ord = a.cmp(b);
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            std::cmp::Ordering::Equal
        })
    }

    fn add(&self, other: &Self) -> Self {
        let len = self.0.len().max(other.0.len());
        let mut out = Vec::with_capacity(len + 1);
        let mut carry = 0_u64;
        for i in 0..len {
            let a = u128::from(*self.0.get(i).unwrap_or(&0));
            let b = u128::from(*other.0.get(i).unwrap_or(&0));
            let (lo, hi) = split_u128(a + b + u128::from(carry));
            out.push(lo);
            carry = hi;
        }
        if carry != 0 {
            out.push(carry);
        }
        Self::from_limbs(out)
    }

    fn sub(&self, other: &Self) -> Self {
        let mut out = Vec::with_capacity(self.0.len());
        let mut borrow = 0_u128;
        for (i, &limb) in self.0.iter().enumerate() {
            let a = u128::from(limb);
            let b = u128::from(*other.0.get(i).unwrap_or(&0)) + borrow;
            if a >= b {
                out.push(split_u128(a - b).0);
                borrow = 0;
            } else {
                out.push(split_u128((1_u128 << 64) + a - b).0);
                borrow = 1;
            }
        }
        assert_eq!(borrow, 0);
        Self::from_limbs(out)
    }

    fn mul(&self, other: &Self) -> Self {
        if self.is_zero() || other.is_zero() {
            return Self::from_u64(0);
        }
        let mut out = vec![0_u64; self.0.len() + other.0.len()];
        for (i, &a) in self.0.iter().enumerate() {
            let mut carry = 0_u64;
            for (j, &b) in other.0.iter().enumerate() {
                let prod =
                    u128::from(a) * u128::from(b) + u128::from(out[i + j]) + u128::from(carry);
                let (lo, hi) = split_u128(prod);
                out[i + j] = lo;
                carry = hi;
            }
            out[i + other.0.len()] = carry;
        }
        Self::from_limbs(out)
    }

    fn bit_len(&self) -> usize {
        self.0.last().map_or(0, |&top| {
            (self.0.len() - 1) * 64 + (64 - top.leading_zeros() as usize)
        })
    }

    fn bit(&self, idx: usize) -> bool {
        let limb = idx / 64;
        let shift = idx % 64;
        self.0.get(limb).is_some_and(|&w| (w >> shift) & 1 != 0)
    }

    fn shl1(&mut self, carry_bit: bool) {
        let mut carry = u64::from(carry_bit);
        for w in &mut self.0 {
            let next = *w >> 63;
            *w = (*w << 1) | carry;
            carry = next;
        }
        if carry != 0 {
            self.0.push(carry);
        }
    }

    fn div_rem(&self, divisor: &Self) -> (Self, Self) {
        assert!(!divisor.is_zero());
        let bits = self.bit_len();
        let mut q = vec![0_u64; self.0.len()];
        let mut r = Self::from_u64(0);
        for i in (0..bits).rev() {
            r.shl1(self.bit(i));
            if r.cmp_val(divisor) != std::cmp::Ordering::Less {
                r = r.sub(divisor);
                q[i / 64] |= 1_u64 << (i % 64);
            }
        }
        (Self::from_limbs(q), r)
    }

    fn rem_u64(&self, m: u64) -> u64 {
        let m128 = u128::from(m);
        let mut rem = 0_u128;
        for &w in self.0.iter().rev() {
            rem = ((rem << 64) | u128::from(w)) % m128;
        }
        split_u128(rem).0
    }

    fn to_be_bytes(&self) -> Vec<u8> {
        if self.is_zero() {
            return vec![0];
        }
        let mut out = Vec::with_capacity(self.0.len() * 8);
        for &w in self.0.iter().rev() {
            out.extend_from_slice(&w.to_be_bytes());
        }
        let first_nz = out.iter().position(|&b| b != 0).unwrap_or(out.len() - 1);
        out[first_nz..].to_vec()
    }
}

/// Modular inverse `a^-1 mod m` via extended Euclidean algorithm (all unsigned via sign tracking).
fn mod_inv(a: &BigUint, m: &BigUint) -> BigUint {
    let mut t_val = BigUint::from_u64(0);
    let mut t_neg = false;
    let mut new_t_val = BigUint::from_u64(1);
    let mut new_t_neg = false;
    let mut r = m.clone();
    let mut new_r = a.div_rem(m).1;

    while !new_r.is_zero() {
        let (q, next_r) = r.div_rem(&new_r);
        r = new_r;
        new_r = next_r;

        let q_nt = q.mul(&new_t_val);
        let (next_t_val, next_t_neg) = if t_neg != new_t_neg {
            (t_val.add(&q_nt), t_neg)
        } else if t_val.cmp_val(&q_nt) != std::cmp::Ordering::Less {
            (t_val.sub(&q_nt), t_neg)
        } else {
            (q_nt.sub(&t_val), !new_t_neg)
        };
        t_val = new_t_val;
        t_neg = new_t_neg;
        new_t_val = next_t_val;
        new_t_neg = next_t_neg;
    }
    assert_eq!(r, BigUint::from_u64(1));
    if t_neg && !t_val.is_zero() {
        m.sub(&t_val)
    } else {
        t_val
    }
}

// 1024-bit fixed-limb Montgomery arithmetic for fast Miller-Rabin primality tests.
const LIMBS: usize = 16;

fn mont_inv64(m0: u64) -> u64 {
    let mut inv = 1_u64;
    for _ in 0..6 {
        inv = inv.wrapping_mul(2_u64.wrapping_sub(m0.wrapping_mul(inv)));
    }
    inv.wrapping_neg()
}

fn ge16(a: &[u64; LIMBS], b: &[u64; LIMBS]) -> bool {
    for (&av, &bv) in a.iter().rev().zip(b.iter().rev()) {
        if av != bv {
            return av > bv;
        }
    }
    true
}

fn sub16(a: &[u64; LIMBS], b: &[u64; LIMBS]) -> [u64; LIMBS] {
    let mut out = [0_u64; LIMBS];
    let mut borrow = 0_u128;
    for ((slot, &av), &bv) in out.iter_mut().zip(a.iter()).zip(b.iter()) {
        let a128 = u128::from(av);
        let b128 = u128::from(bv) + borrow;
        if a128 >= b128 {
            *slot = split_u128(a128 - b128).0;
            borrow = 0;
        } else {
            *slot = split_u128((1_u128 << 64) + a128 - b128).0;
            borrow = 1;
        }
    }
    out
}

fn mont_mul(
    lhs: &[u64; LIMBS], rhs: &[u64; LIMBS], modulus: &[u64; LIMBS], m0_inv: u64,
) -> [u64; LIMBS] {
    let mut acc = [0_u64; LIMBS + 2];
    for &ai in lhs {
        let mut carry = 0_u64;
        for (slot, &bj) in acc[..LIMBS].iter_mut().zip(rhs.iter()) {
            let (lo, hi) =
                split_u128(u128::from(*slot) + u128::from(ai) * u128::from(bj) + u128::from(carry));
            *slot = lo;
            carry = hi;
        }
        let (lo, hi) = split_u128(u128::from(acc[LIMBS]) + u128::from(carry));
        acc[LIMBS] = lo;
        acc[LIMBS + 1] = hi;

        let factor = acc[0].wrapping_mul(m0_inv);
        let mut carry =
            split_u128(u128::from(acc[0]) + u128::from(factor) * u128::from(modulus[0])).1;
        for j in 1..LIMBS {
            let (lo, hi) = split_u128(
                u128::from(acc[j])
                    + u128::from(factor) * u128::from(modulus[j])
                    + u128::from(carry),
            );
            acc[j - 1] = lo;
            carry = hi;
        }
        let (lo, hi) = split_u128(u128::from(acc[LIMBS]) + u128::from(carry));
        acc[LIMBS - 1] = lo;
        acc[LIMBS] = acc[LIMBS + 1] + hi;
        acc[LIMBS + 1] = 0;
    }
    let mut out = [0_u64; LIMBS];
    out.copy_from_slice(&acc[..LIMBS]);
    if acc[LIMBS] != 0 || ge16(&out, modulus) {
        sub16(&out, modulus)
    } else {
        out
    }
}

fn compute_r2(modulus: &[u64; LIMBS]) -> [u64; LIMBS] {
    let mut r = [0_u64; LIMBS];
    r[0] = 1;
    for _ in 0..(2 * 64 * LIMBS) {
        let mut carry = 0_u64;
        for w in &mut r {
            let next = *w >> 63;
            *w = (*w << 1) | carry;
            carry = next;
        }
        if carry != 0 || ge16(&r, modulus) {
            r = sub16(&r, modulus);
        }
    }
    r
}

fn is_probable_prime_1024(modulus: &[u64; LIMBS]) -> bool {
    let big = BigUint::from_limbs(modulus.to_vec());
    for &sp in &SMALL_PRIMES {
        if big.rem_u64(sp) == 0 {
            return false;
        }
    }
    if big.rem_u64(RSA_E) == 1 {
        return false;
    }

    let mut m_minus_1 = *modulus;
    m_minus_1[0] -= 1;
    let mut odd_exp = m_minus_1;
    let mut two_factors = 0_u32;
    while odd_exp[0] & 1 == 0 {
        for i in 0..LIMBS {
            let next = if i + 1 < LIMBS {
                odd_exp[i + 1] << 63
            } else {
                0
            };
            odd_exp[i] = (odd_exp[i] >> 1) | next;
        }
        two_factors += 1;
    }

    let m0_inv = mont_inv64(modulus[0]);
    let r2 = compute_r2(modulus);
    let mut one = [0_u64; LIMBS];
    one[0] = 1;
    let one_m = mont_mul(&one, &r2, modulus, m0_inv);
    let minus_one_m = mont_mul(&m_minus_1, &r2, modulus, m0_inv);

    for base in [2_u64, 3, 5, 7] {
        let mut base_limbs = [0_u64; LIMBS];
        base_limbs[0] = base;
        let mut power = mont_mul(&base_limbs, &r2, modulus, m0_inv);
        let mut acc = one_m;
        for bit_idx in 0..(64 * LIMBS) {
            if (odd_exp[bit_idx / 64] >> (bit_idx % 64)) & 1 != 0 {
                acc = mont_mul(&acc, &power, modulus, m0_inv);
            }
            power = mont_mul(&power, &power, modulus, m0_inv);
        }
        if acc == one_m || acc == minus_one_m {
            continue;
        }
        let mut witness = true;
        for _ in 1..two_factors {
            acc = mont_mul(&acc, &acc, modulus, m0_inv);
            if acc == minus_one_m {
                witness = false;
                break;
            }
        }
        if witness {
            return false;
        }
    }
    true
}

fn generate_prime_1024() -> BigUint {
    let mut raw = [0_u8; LIMBS * 8];
    loop {
        getrandom::fill(&mut raw).unwrap();
        let mut limbs = [0_u64; LIMBS];
        for (slot, chunk) in limbs.iter_mut().zip(raw.as_chunks::<8>().0) {
            *slot = u64::from_le_bytes(*chunk);
        }
        // Set top two bits (ensures n = p*q is exact 2048 bits) and LSB (odd).
        limbs[LIMBS - 1] |= 0xC000_0000_0000_0000;
        limbs[0] |= 1;
        for _ in 0..256 {
            if is_probable_prime_1024(&limbs) {
                return BigUint::from_limbs(limbs.to_vec());
            }
            let (next, overflow) = limbs[0].overflowing_add(2);
            limbs[0] = next;
            if overflow {
                break;
            }
        }
    }
}

fn der_tag(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let len = u16::try_from(body.len()).unwrap();
    if let Ok(short) = u8::try_from(len) {
        if short < 0x80 {
            out.push(short);
        } else {
            out.push(0x81);
            out.push(short);
        }
    } else {
        out.push(0x82);
        out.extend_from_slice(&len.to_be_bytes());
    }
    out.extend_from_slice(body);
    out
}

fn der_int(n: &BigUint) -> Vec<u8> {
    let mut bytes = n.to_be_bytes();
    if bytes[0] & 0x80 != 0 {
        bytes.insert(0, 0);
    }
    der_tag(0x02, &bytes)
}

fn generate_ephemeral_rsa2048_keypair() -> KeyPair {
    let mut prime_p = generate_prime_1024();
    let mut prime_q = generate_prime_1024();
    while prime_p == prime_q {
        prime_q = generate_prime_1024();
    }
    if prime_p.cmp_val(&prime_q) == std::cmp::Ordering::Less {
        std::mem::swap(&mut prime_p, &mut prime_q);
    }
    let one = BigUint::from_u64(1);
    let pub_exp = BigUint::from_u64(RSA_E);
    let modulus = prime_p.mul(&prime_q);
    let p_minus_1 = prime_p.sub(&one);
    let q_minus_1 = prime_q.sub(&one);
    let phi = p_minus_1.mul(&q_minus_1);
    let priv_exp = mod_inv(&pub_exp, &phi);
    let dp = priv_exp.div_rem(&p_minus_1).1;
    let dq = priv_exp.div_rem(&q_minus_1).1;
    let qi = mod_inv(&prime_q, &prime_p);

    let mut rsa_body = Vec::new();
    for field in [
        &BigUint::from_u64(0),
        &modulus,
        &pub_exp,
        &priv_exp,
        &prime_p,
        &prime_q,
        &dp,
        &dq,
        &qi,
    ] {
        rsa_body.extend_from_slice(&der_int(field));
    }
    let rsa_der = der_tag(0x30, &rsa_body);

    // PKCS#8 PrivateKeyInfo: version=0, AlgorithmIdentifier(rsaEncryption, NULL), OCTET STRING(rsa_der)
    let alg_id = der_tag(
        0x30,
        &[
            0x06, 0x09, 0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x01, 0x05, 0x00,
        ],
    );
    let mut pkcs8_body = Vec::new();
    pkcs8_body.extend_from_slice(&der_int(&BigUint::from_u64(0)));
    pkcs8_body.extend_from_slice(&alg_id);
    pkcs8_body.extend_from_slice(&der_tag(0x04, &rsa_der));
    let pkcs8_der = der_tag(0x30, &pkcs8_body);

    KeyPair::from_pkcs8_der_and_sign_algo(&PrivatePkcs8KeyDer::from(pkcs8_der), &PKCS_RSA_SHA256)
        .unwrap()
}

/// Read one MQTT 3.1.1 packet `(fixed_header, remaining_len)` from `stream`, returning `None`
/// on clean EOF before the first byte.
async fn read_mqtt_packet<S: AsyncRead + Unpin>(stream: &mut S) -> Option<(u8, usize)> {
    let mut header = [0_u8; 1];
    let n = stream.read(&mut header).await.unwrap();
    if n == 0 {
        return None;
    }
    assert_eq!(n, 1);
    let mut rem_len = 0_usize;
    let mut shift = 0_u32;
    loop {
        let byte = stream.read_u8().await.unwrap();
        rem_len |= usize::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            break;
        }
        shift += 7;
    }
    let mut body = vec![0_u8; rem_len];
    stream.read_exact(&mut body).await.unwrap();
    Some((header[0], rem_len))
}

#[tokio::test]
async fn rsa2048_ca_and_leaf_over_tls12_only_broker_negotiates_mqtt_and_close_notify() {
    let ca_key = generate_ephemeral_rsa2048_keypair();
    let mut ca_params = CertificateParams::default();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "tethercam RSA-2048 Test CA");
    ca_params.distinguished_name = dn;
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca_params, ca_key);

    let leaf_key = generate_ephemeral_rsa2048_keypair();
    let mut leaf_params = CertificateParams::default();
    leaf_params.subject_alt_names =
        vec![SanType::DnsName("broker.example.test".try_into().unwrap())];
    let leaf_cert = leaf_params.signed_by(&leaf_key, &issuer).unwrap();

    let dir = TempDir::new().unwrap();
    let ca_path = dir.path().join("rsa-ca.pem");
    std::fs::write(&ca_path, ca_cert.pem()).unwrap();

    // TLS 1.2-only server with RSA-2048 leaf certificate.
    let server_cfg =
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS12])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf_cert.der().clone()],
                PrivateKeyDer::try_from(leaf_key.serialize_der()).unwrap(),
            )
            .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(server_cfg));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let (connected_tx, connected_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut tls = acceptor.accept(tcp).await.unwrap();
        assert_eq!(
            tls.get_ref().1.protocol_version(),
            Some(rustls::ProtocolVersion::TLSv1_2)
        );
        let (hdr, _) = read_mqtt_packet(&mut tls).await.unwrap();
        assert_eq!(hdr >> 4, 1);
        tls.write_all(&[0x20, 0x02, 0x00, 0x00]).await.unwrap();
        tls.flush().await.unwrap();
        for _ in 0..3 {
            let (hdr, _) = read_mqtt_packet(&mut tls).await.unwrap();
            assert_eq!(hdr >> 4, 3);
        }
        let _ = connected_tx.send(());

        // Drain offline PUBLISH and DISCONNECT until clean TLS close_notify EOF (0).
        let mut saw_disconnect = false;
        while let Some((hdr, rem_len)) = read_mqtt_packet(&mut tls).await {
            if hdr == 0xE0 && rem_len == 0 {
                saw_disconnect = true;
            }
        }
        assert!(saw_disconnect);
    });

    let mqtt_cfg = MqttConfig::new(
        Secret::new("synthetic-user".into()),
        Secret::new("synthetic-pass".into()),
        "tethercam-rsa-tls12",
        "tethercam_rsa_tls12",
        "run1",
    );
    let (_sink, client) = MqttClient::new(mqtt_cfg).unwrap();
    let mut tls_cfg = MqttTlsConfig::new("127.0.0.1", addr.port());
    tls_cfg.ca_cert_path = Some(ca_path);
    tls_cfg.server_name = Some("broker.example.test".into());
    let connector = MqttTlsConnector::new(tls_cfg).unwrap();

    let (stop_tx, stop_rx) = oneshot::channel();
    let client_task = tokio::spawn(client.run(connector, async move {
        let _ = stop_rx.await;
    }));

    tokio::time::timeout(Duration::from_secs(5), connected_rx)
        .await
        .unwrap()
        .unwrap();
    stop_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), client_task)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}
