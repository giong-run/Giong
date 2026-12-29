//! X25519MLKEM768 (RFC 10024): the key exchange of TLS 1.3 that stays
//! secret from an attacker with a quantum computer, as long as either
//! X25519 or ML-KEM-768 holds. Both halves are this module's: X25519 is
//! [`x25519`], which also stands in for *ring*'s plain X25519 group
//! ([`X25519_GROUP`]), and ML-KEM-768 is [`mlkem`], since *ring* has none.
//!
//! A connection recorded today and decrypted once such a computer exists
//! is protected by its key exchange alone, so this group is offered first.
//! A peer that does not know it gets plain X25519 with no extra round
//! trip: a client sends both key shares. `GIONG_TLS_KX=post-quantum-only`
//! refuses such a peer instead ([`Kx`]).
//!
//! Certificates and handshakes signed with ML-DSA ([`mldsa`]) are
//! accepted too: a private PKI can issue them today, and a signature
//! stays unforgeable by a quantum computer only if it is one. A server or
//! client whose own certificate has an ML-DSA key signs its handshakes
//! with [`mldsa_sign`].
//!
//! ECDSA signatures on P-384, the classical curve a PKI moves to while
//! 256-bit curves fall out of favour, are checked by [`p384`] in place of
//! *ring*'s code, which is three times slower for that curve.
//!
//! giong-tls and giong-quic each keep an identical copy of the files in
//! `src/pq`; a change to one goes to both.

use std::io::Write as _;
use std::ptr;
use std::sync::atomic::{compiler_fence, Ordering};
use std::sync::{Arc, OnceLock};

use ring::rand::{SecureRandom, SystemRandom};
use rustls::client::{KeyShareSelection, KeyShareSelector};
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::crypto::{
    ActiveKeyExchange, CompletedKeyExchange, CryptoProvider, KeyProvider, SharedSecret,
    SupportedKxGroup,
};
use rustls::pki_types::{
    alg_id, AlgorithmIdentifier, InvalidSignature, PrivateKeyDer, SignatureVerificationAlgorithm,
    SubjectPublicKeyInfoDer,
};
use rustls::sign::{Signer, SigningKey};
use rustls::{
    Error, NamedGroup, PeerMisbehaved, ProtocolVersion, SignatureAlgorithm, SignatureScheme,
};

/// Defines a function whose body is compiled twice on x86-64: as for any
/// processor, and for those with AVX2 and BMI, which run that copy. The
/// text is the same and safe, so the two give the same answer; the second
/// handles 16 coefficients at a time where the first handles 8, and Keccak
/// gets the three-operand instructions it is written for.
///
/// What the body calls is compiled for those processors too only where it
/// is inlined, hence the `#[inline(always)]` on this module's helpers.
macro_rules! wide {
    ($(#[$attr:meta])* $vis:vis fn $name:ident($($arg:ident: $ty:ty),* $(,)?) $(-> $ret:ty)? $body:block) => {
        $(#[$attr])*
        $vis fn $name($($arg: $ty),*) $(-> $ret)? {
            #[inline(always)]
            fn any($($arg: $ty),*) $(-> $ret)? $body
            #[cfg(target_arch = "x86_64")]
            {
                #[target_feature(enable = "avx2,bmi1,bmi2")]
                unsafe fn wide($($arg: $ty),*) $(-> $ret)? {
                    any($($arg),*)
                }
                if super::has_wide() {
                    // SAFETY: the processor has the three features `wide`
                    // is compiled for: `has_wide` asked it.
                    return unsafe { wide($($arg),*) };
                }
            }
            any($($arg),*)
        }
    };
}

pub(crate) mod ct;
pub(crate) mod mldsa;
pub(crate) mod mldsa_sign;
pub(crate) mod mlkem;
pub(crate) mod p384;
pub(crate) mod sha3;
pub(crate) mod x25519;

/// The bytes of an X25519 public key, and of its shared secret.
const X25519_LEN: usize = 32;
/// A client's key share: the ML-KEM encapsulation key, then the X25519
/// public key (RFC 10024, section 4.1; ML-KEM comes first in this group).
pub(crate) const CLIENT_SHARE: usize = mlkem::ENCAPS_KEY + X25519_LEN;
/// A server's key share: the ML-KEM ciphertext, then the X25519 public key.
pub(crate) const SERVER_SHARE: usize = mlkem::CIPHERTEXT + X25519_LEN;
/// An uncompressed P-384 point: 0x04, then x and y.
const P384_POINT: usize = 97;
/// The bytes of a client's SecP384r1MLKEM1024 key share: the P-384 point,
/// then the ML-KEM-1024 encapsulation key.
pub(crate) const CLIENT_SHARE_1024: usize = P384_POINT + mlkem::ENCAPS_KEY_1024;
/// The bytes of a server's: its P-384 point, then the ciphertext.
pub(crate) const SERVER_SHARE_1024: usize = P384_POINT + mlkem::CIPHERTEXT_1024;

/// An integer type: any bytes, zeros included, are a value of it. It has
/// no padding and no invalid bit patterns, which is what lets `wipe` see a
/// slice of it as a slice of `u64`: never implement it for anything but
/// plain integers.
pub(crate) trait Plain: Copy {}
impl Plain for u8 {}
impl Plain for i8 {}
impl Plain for i16 {}
impl Plain for i32 {}
impl Plain for u64 {}
impl Plain for i64 {}

/// Overwrites a secret with zeros. The writes are volatile and followed by
/// a compiler fence, so the compiler cannot drop them as dead stores to
/// memory about to be freed. They are eight bytes wide where the secret
/// lies on a boundary of eight: a key exchange wipes some 30,000 bytes,
/// and a volatile write is one the compiler may not join with the next.
pub(crate) fn wipe<T: Plain>(secret: &mut [T]) {
    // SAFETY: a `Plain` type is an integer, whose bytes may be any bytes:
    // the aligned middle of the slice is as much a slice of `u64`.
    let (head, words, tail) = unsafe { secret.align_to_mut::<u64>() };
    for item in head.iter_mut().chain(tail) {
        // SAFETY: a valid, aligned reference, and zeros are a `T`.
        unsafe { ptr::write_volatile(item, std::mem::zeroed()) };
    }
    for word in words {
        // SAFETY: a valid, aligned reference.
        unsafe { ptr::write_volatile(word, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

/// Whether this processor runs the code compiled for AVX2 and BMI (see
/// `wide!`) and Keccak on four states at once. Never on another
/// architecture; never in a build with `--cfg giong_pq_portable`, which is
/// how a benchmark measures the other code on a processor that has them.
#[inline]
pub(crate) fn has_wide() -> bool {
    #[cfg(all(target_arch = "x86_64", not(giong_pq_portable)))]
    {
        #[cfg(any(test, fuzzing))]
        if PORTABLE.with(std::cell::Cell::get) {
            return false;
        }
        std::is_x86_feature_detected!("avx2")
            && std::is_x86_feature_detected!("bmi1")
            && std::is_x86_feature_detected!("bmi2")
    }
    #[cfg(not(all(target_arch = "x86_64", not(giong_pq_portable))))]
    false
}

/// Whether this processor has AVX-512F and AVX-512VL besides what
/// [`has_wide`] asks for, which Keccak on four states uses where the
/// compiler is new enough to compile for them (`giong_avx512`, set by
/// the build script from Rust 1.89 on).
#[cfg(all(target_arch = "x86_64", giong_avx512))]
#[inline]
pub(crate) fn has_avx512() -> bool {
    has_wide()
        && std::is_x86_feature_detected!("avx512f")
        && std::is_x86_feature_detected!("avx512vl")
}

#[cfg(any(test, fuzzing))]
thread_local! {
    /// Set while a test runs the code for any processor.
    static PORTABLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` with the code for any processor, whatever this one has: tests
/// and the fuzz target check both codes this way.
#[cfg(any(test, fuzzing))]
#[allow(dead_code)]
pub(crate) fn portable<R>(f: impl FnOnce() -> R) -> R {
    let before = PORTABLE.with(|p| p.replace(true));
    let result = f();
    PORTABLE.with(|p| p.set(before));
    result
}

/// `provider` with the post-quantum algorithms of this module: it offers
/// X25519MLKEM768 ahead of its other key exchange groups, accepts ML-DSA
/// signatures on certificates and handshakes, on the client and the
/// server, and signs with an ML-DSA private key (PKCS#8, RFC 9881) of its
/// own.
///
/// The X25519 group is this module's too ([`X25519_GROUP`]), in the place
/// of *ring*'s.
///
/// Environment variables, read once per process, change this:
/// `GIONG_TLS_KX=classical` leaves the key exchange groups as they are,
/// *ring*'s X25519 and secp384r1 included, for a network path that drops a
/// ClientHello of two packets (the key share is 1,216 bytes);
/// `GIONG_TLS_KX=post-quantum-only` keeps X25519MLKEM768 and
/// SecP384r1MLKEM1024 alone, so a peer without either is refused ([`Kx`]); `GIONG_TLS_SIG=classical` leaves the
/// signature algorithms as they are (*ring*'s, P-384 included), should a
/// fault be found in this crate's ML-DSA or P-384 before an upgrade can be
/// made (an ML-DSA private key is
/// then refused, as *ring* refuses it).
pub(crate) fn post_quantum(mut provider: CryptoProvider) -> CryptoProvider {
    match kx() {
        Kx::Hybrid => {
            fastest_first(&mut provider.kx_groups);
            own_x25519(&mut provider.kx_groups);
            for group in &mut provider.kx_groups {
                if group.name() == NamedGroup::secp384r1 {
                    *group = &SECP384R1;
                }
            }
            provider.kx_groups.insert(0, &X25519MLKEM768);
            provider.kx_groups.insert(1, &SECP384R1MLKEM1024);
        }
        Kx::Classical => fastest_first(&mut provider.kx_groups),
        Kx::PostQuantumOnly => provider.kx_groups = vec![&X25519MLKEM768, &SECP384R1MLKEM1024],
    }
    if !sig_classical() {
        provider.signature_verification_algorithms =
            with_ml_dsa(provider.signature_verification_algorithms);
        provider.key_provider = with_own_keys(provider.key_provider);
    }
    provider
}

/// `keys` (*ring*'s, which every caller passes), and ML-DSA and P-384
/// private keys before it: built once, from the first passed; others are left as they
/// are.
fn with_own_keys(keys: &'static dyn KeyProvider) -> &'static dyn KeyProvider {
    static WITH: OnceLock<OwnKeys> = OnceLock::new();
    let with = WITH.get_or_init(|| OwnKeys { others: keys });
    if !ptr::addr_eq(with.others, keys) {
        return keys;
    }
    with
}

/// Loads ML-DSA private keys in PKCS#8 form and P-384 ones in PKCS#8 or
/// SEC 1 form, and hands every other key to `others`.
#[derive(Debug)]
struct OwnKeys {
    others: &'static dyn KeyProvider,
}

impl KeyProvider for OwnKeys {
    fn load_private_key(&self, key: PrivateKeyDer<'static>) -> Result<Arc<dyn SigningKey>, Error> {
        let refused = |why: &str| Error::General(why.into());
        match &key {
            PrivateKeyDer::Pkcs8(der) => {
                let der = der.secret_pkcs8_der();
                if let Some(found) = mldsa_sign::from_pkcs8(der) {
                    return Ok(Arc::new(MlDsaKey::new(found.map_err(refused)?)));
                }
                if let Some(found) = p384::secret::from_pkcs8(der) {
                    return Ok(Arc::new(P384Key::new(found.map_err(refused)?)));
                }
            }
            PrivateKeyDer::Sec1(der) => {
                if let Some(found) = p384::secret::from_sec1(der.secret_sec1_der()) {
                    return Ok(Arc::new(P384Key::new(found.map_err(refused)?)));
                }
            }
            _ => {}
        }
        self.others.load_private_key(key)
    }

    fn fips(&self) -> bool {
        false
    }
}

/// An ML-DSA private key as rustls signs with one: one signature scheme,
/// that of its parameter set (draft-ietf-tls-mldsa), TLS 1.3 only.
struct MlDsaKey {
    key: Arc<mldsa_sign::SigningKey>,
    scheme: SignatureScheme,
    spki: Vec<u8>,
}

impl MlDsaKey {
    fn new(key: mldsa_sign::SigningKey) -> Self {
        let (scheme, id) = [
            (
                &mldsa::ML_DSA_44,
                SignatureScheme::ML_DSA_44,
                alg_id::ML_DSA_44,
            ),
            (
                &mldsa::ML_DSA_65,
                SignatureScheme::ML_DSA_65,
                alg_id::ML_DSA_65,
            ),
            (
                &mldsa::ML_DSA_87,
                SignatureScheme::ML_DSA_87,
                alg_id::ML_DSA_87,
            ),
        ]
        .into_iter()
        .find(|(p, _, _)| ptr::eq(*p, key.params()))
        .map(|(_, scheme, id)| (scheme, id))
        .expect("one of the three parameter sets");
        let spki = rustls::sign::public_key_to_spki(&id, key.public_key()).to_vec();
        Self {
            key: Arc::new(key),
            scheme,
            spki,
        }
    }
}

impl std::fmt::Debug for MlDsaKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MlDsaKey")
            .field("scheme", &self.scheme)
            .finish_non_exhaustive()
    }
}

impl SigningKey for MlDsaKey {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        offered.contains(&self.scheme).then(|| {
            Box::new(MlDsaSigner {
                key: self.key.clone(),
                scheme: self.scheme,
            }) as Box<dyn Signer>
        })
    }

    fn public_key(&self) -> Option<SubjectPublicKeyInfoDer<'_>> {
        Some(SubjectPublicKeyInfoDer::from(self.spki.as_slice()))
    }

    /// No TLS 1.2 algorithm: as aws-lc-rs' provider says of its ML-DSA
    /// keys, which keeps them out of TLS 1.2.
    fn algorithm(&self) -> SignatureAlgorithm {
        SignatureAlgorithm::Unknown(0)
    }
}

struct MlDsaSigner {
    key: Arc<mldsa_sign::SigningKey>,
    scheme: SignatureScheme,
}

impl std::fmt::Debug for MlDsaSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MlDsaSigner")
            .field("scheme", &self.scheme)
            .finish_non_exhaustive()
    }
}

impl Signer for MlDsaSigner {
    /// Hedged: 32 fresh random bytes in each signature (FIPS 204, 3.4).
    /// TLS 1.3 signs with an empty context.
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, Error> {
        let mut rnd = random::<32>()?;
        let signature = self.key.sign(message, &[], &rnd);
        wipe(&mut rnd);
        signature.ok_or_else(|| Error::General("ML-DSA signing failed".into()))
    }

    fn scheme(&self) -> SignatureScheme {
        self.scheme
    }
}

/// A P-384 private key as rustls signs with one: ECDSA with SHA-384, the
/// one scheme TLS 1.3 pairs with the curve (TLS 1.2 too).
struct P384Key {
    key: Arc<p384::secret::SecretKey>,
    spki: Vec<u8>,
}

impl P384Key {
    fn new(key: p384::secret::SecretKey) -> Self {
        let spki = rustls::sign::public_key_to_spki(&alg_id::ECDSA_P384, key.public_key()).to_vec();
        Self {
            key: Arc::new(key),
            spki,
        }
    }
}

impl std::fmt::Debug for P384Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("P384Key").finish_non_exhaustive()
    }
}

impl SigningKey for P384Key {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        offered
            .contains(&SignatureScheme::ECDSA_NISTP384_SHA384)
            .then(|| Box::new(P384Signer(self.key.clone())) as Box<dyn Signer>)
    }

    fn public_key(&self) -> Option<SubjectPublicKeyInfoDer<'_>> {
        Some(SubjectPublicKeyInfoDer::from(self.spki.as_slice()))
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        SignatureAlgorithm::ECDSA
    }
}

struct P384Signer(Arc<p384::secret::SecretKey>);

impl std::fmt::Debug for P384Signer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("P384Signer").finish_non_exhaustive()
    }
}

impl Signer for P384Signer {
    /// Hedged: the nonce comes from the key, the message and 32 fresh
    /// random bytes ([`p384::secret::SecretKey::sign`]).
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, Error> {
        let digest = ring::digest::digest(&ring::digest::SHA384, message);
        // r or s is zero once in 2^380 tries: try again with new bytes.
        for _ in 0..4 {
            let mut entropy = random::<32>()?;
            let signed = self.0.sign(digest.as_ref(), &entropy);
            wipe(&mut entropy);
            if let Some((r, s)) = signed {
                return Ok(p384::secret::encode_signature(&r, &s));
            }
        }
        Err(Error::General("ECDSA P-384 signing failed".into()))
    }

    fn scheme(&self) -> SignatureScheme {
        SignatureScheme::ECDSA_NISTP384_SHA384
    }
}

/// ECDH on secp384r1 with [`p384::secret`], in place of *ring*'s (TLS 1.3
/// and 1.2).
#[derive(Debug)]
pub(crate) struct Secp384r1;

pub(crate) static SECP384R1: Secp384r1 = Secp384r1;

impl SupportedKxGroup for Secp384r1 {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let key = p384_key()?;
        let public = key.public_key();
        Ok(Box::new(P384Exchange { key, public }))
    }

    /// The server's side, in one step: a key pair and the secret shared
    /// with the client's share, with one inversion for both.
    fn start_and_complete(&self, peer: &[u8]) -> Result<CompletedKeyExchange, Error> {
        let key = p384_key()?;
        let (public, mut secret) = key.public_key_and_agree(peer).ok_or_else(invalid_share)?;
        let shared = SharedSecret::from(&secret[..]);
        wipe(&mut secret);
        Ok(CompletedKeyExchange {
            group: self.name(),
            pub_key: public.to_vec(),
            secret: shared,
        })
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::secp384r1
    }
}

/// A fresh P-384 private key.
fn p384_key() -> Result<p384::secret::SecretKey, Error> {
    // 48 random bytes are a key but once in 2^190 (zero, or n or above):
    // draw again then.
    for _ in 0..4 {
        let mut bytes = random::<48>()?;
        let key = p384::secret::SecretKey::from_bytes(&bytes);
        wipe(&mut bytes);
        if let Some(key) = key {
            return Ok(key);
        }
    }
    Err(Error::FailedToGetRandomBytes)
}

struct P384Exchange {
    key: p384::secret::SecretKey,
    public: [u8; 97],
}

impl ActiveKeyExchange for P384Exchange {
    /// The peer's share must be an uncompressed point on the curve (RFC
    /// 8446, 4.2.8.2), checked before it is used.
    fn complete(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, Error> {
        let mut secret = self.key.agree(peer).ok_or_else(invalid_share)?;
        let shared = SharedSecret::from(&secret[..]);
        wipe(&mut secret);
        Ok(shared)
    }

    fn pub_key(&self) -> &[u8] {
        &self.public
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::secp384r1
    }
}

/// Which key exchange groups a configuration offers and accepts, from
/// `GIONG_TLS_KX`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kx {
    /// Unset or empty: X25519MLKEM768 first, then SecP384r1MLKEM1024, the
    /// classical groups after them for peers that lack both.
    Hybrid,
    /// `classical`: the classical groups alone.
    Classical,
    /// `post-quantum-only`: the two hybrids alone, X25519MLKEM768 first.
    /// A client without either is refused, a server without either
    /// refuses this client, and TLS 1.2,
    /// which has no post-quantum group, is never agreed: every connection
    /// recorded today stays secret from a quantum computer, and from an
    /// attack on X25519 alone. It is what NSA's advisory PP-26-4956 asks of
    /// links between a service's own parts ("block fallback to classical
    /// defaults"); a refused handshake fails with `GIONG-E2016`.
    ///
    /// Any other value is taken as this one, and said so once on standard
    /// error and in every refusal ([`kx_setting`]): a setting meant to
    /// refuse classical peers must not accept them for a typing slip, and
    /// the slip the other way (`clasical`) shows at the first refusal.
    PostQuantumOnly,
}

/// What a variable this module reads was set to: unset (or empty), one of
/// `known`, or something else, which is kept to be named in messages.
enum Setting {
    Unset,
    Known(&'static str),
    Unknown(String),
}

fn setting(name: &str, known: &[&'static str]) -> Setting {
    match std::env::var_os(name) {
        None => Setting::Unset,
        Some(v) if v.is_empty() => Setting::Unset,
        Some(v) => match known.iter().find(|k| v == **k) {
            Some(k) => Setting::Known(k),
            None => {
                let value = v.to_string_lossy().into_owned();
                let _ = writeln!(
                    std::io::stderr(),
                    "giong-tls: {name}={value:?} is not a value giong-tls knows ({}): it is \
                     taken as {}",
                    known.join(", "),
                    known[known.len() - 1]
                );
                Setting::Unknown(value)
            }
        },
    }
}

/// `GIONG_TLS_KX` as read once: the [`Kx`] and an unknown value, if any.
fn kx_read() -> &'static (Kx, Option<String>) {
    static KX: OnceLock<(Kx, Option<String>)> = OnceLock::new();
    KX.get_or_init(
        || match setting("GIONG_TLS_KX", &["classical", "post-quantum-only"]) {
            Setting::Unset => (Kx::Hybrid, None),
            Setting::Known("classical") => (Kx::Classical, None),
            Setting::Known(_) => (Kx::PostQuantumOnly, None),
            Setting::Unknown(value) => (Kx::PostQuantumOnly, Some(value)),
        },
    )
}

/// The [`Kx`] of this process, read once.
pub(crate) fn kx() -> Kx {
    kx_read().0
}

/// How the refusals of [`Kx::PostQuantumOnly`] name the setting:
/// `GIONG_TLS_KX=post-quantum-only`, or the unknown value taken as it.
pub(crate) fn kx_setting() -> String {
    match &kx_read().1 {
        None => "GIONG_TLS_KX=post-quantum-only".to_string(),
        Some(value) => format!(
            "GIONG_TLS_KX={value:?} (not a value giong-tls knows, taken as post-quantum-only)"
        ),
    }
}

/// Whether `GIONG_TLS_SIG` leaves *ring*'s signature algorithms alone,
/// read once: `classical`, and any value giong-tls does not know, which is
/// taken as the setting that runs none of this module's verification, the
/// one a fault found in it would call for.
fn sig_classical() -> bool {
    static SIG: OnceLock<bool> = OnceLock::new();
    *SIG.get_or_init(|| !matches!(setting("GIONG_TLS_SIG", &["classical"]), Setting::Unset))
}

/// One parameter set of ML-DSA as rustls and webpki see a signature
/// algorithm: the key and the signature carry the same identifier
/// (RFC 9881), and TLS 1.3 signs with an empty context.
#[derive(Debug)]
pub(crate) struct MlDsa {
    params: &'static mldsa::Params,
    id: AlgorithmIdentifier,
}

impl SignatureVerificationAlgorithm for MlDsa {
    fn verify_signature(
        &self,
        public_key: &[u8],
        message: &[u8],
        signature: &[u8],
    ) -> Result<(), InvalidSignature> {
        match mldsa::verify(self.params, public_key, message, &[], signature) {
            true => Ok(()),
            false => Err(InvalidSignature),
        }
    }

    fn public_key_alg_id(&self) -> AlgorithmIdentifier {
        self.id
    }

    fn signature_alg_id(&self) -> AlgorithmIdentifier {
        self.id
    }
}

pub(crate) static ML_DSA_44: MlDsa = MlDsa {
    params: &mldsa::ML_DSA_44,
    id: alg_id::ML_DSA_44,
};
pub(crate) static ML_DSA_65: MlDsa = MlDsa {
    params: &mldsa::ML_DSA_65,
    id: alg_id::ML_DSA_65,
};
pub(crate) static ML_DSA_87: MlDsa = MlDsa {
    params: &mldsa::ML_DSA_87,
    id: alg_id::ML_DSA_87,
};

type Verifier = &'static dyn SignatureVerificationAlgorithm;

/// The TLS 1.3 signature schemes of ML-DSA (draft-ietf-tls-mldsa), and
/// the algorithm of each.
static ML_DSA_SCHEMES: [(SignatureScheme, &[Verifier]); 3] = [
    (SignatureScheme::ML_DSA_44, &[&ML_DSA_44]),
    (SignatureScheme::ML_DSA_65, &[&ML_DSA_65]),
    (SignatureScheme::ML_DSA_87, &[&ML_DSA_87]),
];

/// ECDSA on P-384 with one hash, as rustls and webpki see a signature
/// algorithm ([`p384`]).
#[derive(Debug)]
pub(crate) struct EcdsaP384 {
    hash: &'static ring::digest::Algorithm,
    id: AlgorithmIdentifier,
}

impl SignatureVerificationAlgorithm for EcdsaP384 {
    fn verify_signature(
        &self,
        public_key: &[u8],
        message: &[u8],
        signature: &[u8],
    ) -> Result<(), InvalidSignature> {
        let digest = ring::digest::digest(self.hash, message);
        match p384::verify(public_key, digest.as_ref(), signature) {
            true => Ok(()),
            false => Err(InvalidSignature),
        }
    }

    fn public_key_alg_id(&self) -> AlgorithmIdentifier {
        alg_id::ECDSA_P384
    }

    fn signature_alg_id(&self) -> AlgorithmIdentifier {
        self.id
    }
}

pub(crate) static ECDSA_P384_SHA384: EcdsaP384 = EcdsaP384 {
    hash: &ring::digest::SHA384,
    id: alg_id::ECDSA_SHA384,
};
pub(crate) static ECDSA_P384_SHA256: EcdsaP384 = EcdsaP384 {
    hash: &ring::digest::SHA256,
    id: alg_id::ECDSA_SHA256,
};

/// [`p384`]'s verifier for the one `algorithm` is, if it is ECDSA on P-384
/// with SHA-384 or SHA-256; else `algorithm`.
fn own_p384(algorithm: Verifier) -> Verifier {
    if algorithm.public_key_alg_id() != alg_id::ECDSA_P384 {
        return algorithm;
    }
    match algorithm.signature_alg_id() {
        id if id == alg_id::ECDSA_SHA384 => &ECDSA_P384_SHA384,
        id if id == alg_id::ECDSA_SHA256 => &ECDSA_P384_SHA256,
        _ => algorithm,
    }
}

/// `algorithms` and ML-DSA after them, as aws-lc-rs' provider lists them:
/// a client offers the ML-DSA schemes last, and the certificate decides
/// which is used. ECDSA on P-384 is [`p384`]'s in both lists. The lists
/// are built once, from the first algorithms passed (*ring*'s, which every
/// caller passes); others are left as they are.
fn with_ml_dsa(algorithms: WebPkiSupportedAlgorithms) -> WebPkiSupportedAlgorithms {
    struct Lists {
        from: &'static [Verifier],
        all: Vec<Verifier>,
        mapping: Vec<(SignatureScheme, &'static [Verifier])>,
    }
    static LISTS: OnceLock<Lists> = OnceLock::new();
    let lists = LISTS.get_or_init(|| {
        let mut all: Vec<Verifier> = algorithms.all.iter().map(|a| own_p384(*a)).collect();
        all.extend([&ML_DSA_44 as Verifier, &ML_DSA_65, &ML_DSA_87]);
        let mut mapping: Vec<(SignatureScheme, &'static [Verifier])> = algorithms
            .mapping
            .iter()
            .map(|(scheme, list)| {
                let own: Vec<Verifier> = list.iter().map(|a| own_p384(*a)).collect();
                (*scheme, &*Box::leak(own.into_boxed_slice()))
            })
            .collect();
        mapping.extend(ML_DSA_SCHEMES);
        Lists {
            from: algorithms.all,
            all,
            mapping,
        }
    });
    if !ptr::eq(algorithms.all, lists.from) {
        return algorithms;
    }
    WebPkiSupportedAlgorithms {
        all: &lists.all,
        mapping: &lists.mapping,
    }
}

/// The post-quantum groups as they are, then X25519, secp256r1, secp384r1 and
/// what else there is: rustls' order until 0.23.48, which puts secp384r1
/// ahead of the other two. A client sends no share of a group further down
/// ([`FirstShares`]), and a server that wants one asks for it in a round trip
/// of its own.
pub(crate) fn fastest_first(groups: &mut [&'static dyn SupportedKxGroup]) {
    groups.sort_by_key(|group| match group.name() {
        name if is_hybrid(name) => 0,
        NamedGroup::X25519 => 1,
        NamedGroup::secp256r1 => 2,
        NamedGroup::secp384r1 => 3,
        _ => 4,
    });
}

/// Whether a group stands a quantum computer. rustls does not count
/// SecP384r1MLKEM1024.
fn is_hybrid(name: NamedGroup) -> bool {
    name.post_quantum_secure() || name == NamedGroup::secp384r1MLKEM1024
}

/// Which key shares a client sends first: of the first post-quantum group and
/// of the first other one, X25519, whose share is a part of the former's and
/// costs nothing. rustls' own choice counts [`SECP384R1MLKEM1024`] among the
/// others and would send its share of 1,665 bytes.
#[derive(Debug)]
pub(crate) struct FirstShares;

impl KeyShareSelector for FirstShares {
    fn select_key_shares(
        &self,
        hint: Option<usize>,
        supported: &[&'static dyn SupportedKxGroup],
    ) -> KeyShareSelection {
        if let Some(chosen_before) = hint {
            return KeyShareSelection::new().with(chosen_before);
        }
        let first = |hybrid| {
            supported
                .iter()
                .position(|group| is_hybrid(group.name()) == hybrid)
        };
        let mut shares = KeyShareSelection::new();
        for index in [first(true), first(false)].into_iter().flatten() {
            shares.insert(index);
        }
        shares
    }
}

/// `provider` with X25519 and secp256r1 as its only groups, for the clients
/// that [`wants_fast_curve`] tells apart; as it is if it has neither.
///
/// Since 0.23.49 a rustls server ranks the groups itself: a post-quantum one,
/// then secp384r1, then these two, wherever in its list a client has them.
/// OpenSSL's clients before 3.5 and Java's have no post-quantum group, list
/// secp384r1 last and send no share of it: they would wait for one more round
/// trip, and the server would compute on the slower curve.
pub(crate) fn fast_curves_alone(provider: &CryptoProvider) -> CryptoProvider {
    let fast = |group: &&dyn SupportedKxGroup| {
        matches!(group.name(), NamedGroup::X25519 | NamedGroup::secp256r1)
    };
    let mut provider = provider.clone();
    if provider.kx_groups.iter().any(fast) {
        provider.kx_groups.retain(fast);
    }
    provider
}

/// Whether X25519 or secp256r1 comes first in a client's `supported_groups`,
/// of the groups this module's servers have: a server then answers it with
/// [`fast_curves_alone`], so that the client's order decides.
///
/// `hello` is the ClientHello from its handshake header on, or the start of
/// it. `false` where the list is not in there, whatever the reason: the
/// server then offers all it has, which suits every client.
pub(crate) fn wants_fast_curve(hello: &[u8]) -> bool {
    /// Takes a field off `rest`, after its length in `width` bytes.
    fn field<'a>(rest: &mut &'a [u8], width: usize) -> Option<&'a [u8]> {
        let len = rest.get(..width)?;
        let len = len.iter().fold(0, |n, b| n << 8 | usize::from(*b));
        let field = rest.get(width..width + len)?;
        *rest = &rest[width + len..];
        Some(field)
    }
    fn groups(hello: &[u8]) -> Option<&[u8]> {
        // client_hello, the length of the message, version and random.
        if hello.first() != Some(&1) {
            return None;
        }
        let mut rest = hello.get(4 + 2 + 32..)?;
        field(&mut rest, 1)?; // session id
        field(&mut rest, 2)?; // cipher suites
        field(&mut rest, 1)?; // compression methods
        rest = rest.get(2..)?; // the length of the extensions
        loop {
            let kind = rest.get(..2)?;
            rest = &rest[2..];
            let mut body = field(&mut rest, 2)?;
            if kind == [0, 10] {
                return field(&mut body, 2);
            }
        }
    }
    let groups = groups(hello).unwrap_or_default();
    let fast = |group: &[u8]| matches!(group, [0, 0x17] | [0, 0x1d]);
    let other = |group: &[u8]| matches!(group, [0, 0x18] | [0x11, 0xec..=0xed]);
    let ours = groups.chunks_exact(2).find(|g| fast(g) || other(g));
    ours.is_some_and(fast)
}

/// `groups` with this module's X25519 in the place of any other.
fn own_x25519(groups: &mut [&'static dyn SupportedKxGroup]) {
    for group in groups {
        if group.name() == NamedGroup::X25519 {
            *group = &X25519_GROUP;
        }
    }
}

/// X25519MLKEM768 on this crate's X25519 and ML-KEM-768.
#[derive(Debug)]
pub(crate) struct Hybrid;

pub(crate) static X25519MLKEM768: Hybrid = Hybrid;

fn random<const N: usize>() -> Result<[u8; N], Error> {
    let mut bytes = [0; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| Error::FailedToGetRandomBytes)?;
    Ok(bytes)
}

/// An X25519 private key, used once: zeroed when dropped.
struct X25519Key([u8; X25519_LEN]);

impl Drop for X25519Key {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

/// A fresh X25519 key pair: the private key and its public key.
fn x25519_key() -> Result<(X25519Key, [u8; X25519_LEN]), Error> {
    let key = X25519Key(random()?);
    let public = x25519::public_key(&key.0);
    Ok((key, public))
}

/// A server's side of an X25519 exchange in one step: a fresh public key
/// and the secret shared with `peer`, refused as [`x25519_agree`] says.
fn x25519_server(peer: &[u8]) -> Result<([u8; X25519_LEN], [u8; X25519_LEN]), Error> {
    let key = X25519Key(random()?);
    x25519::public_key_and_agree(&key.0, peer).ok_or_else(invalid_share)
}

/// The X25519 secret shared with `peer`; refused when `peer` is not 32
/// bytes or the secret is all zeros (a point of small order), as RFC 7748
/// allows and TLS 1.3 asks (RFC 8446, section 7.4.2).
fn x25519_agree(key: X25519Key, peer: &[u8]) -> Result<[u8; X25519_LEN], Error> {
    x25519::agree(&key.0, peer).ok_or_else(invalid_share)
}

fn invalid_share() -> Error {
    PeerMisbehaved::InvalidKeyShare.into()
}

/// The secret of the group: ML-KEM's, then X25519's (RFC 10024, 4.1).
fn joined(mut mlkem: [u8; mlkem::SHARED], mut x25519: [u8; X25519_LEN]) -> SharedSecret {
    let mut both = [0u8; mlkem::SHARED + X25519_LEN];
    both[..mlkem::SHARED].copy_from_slice(&mlkem);
    both[mlkem::SHARED..].copy_from_slice(&x25519);
    let secret = SharedSecret::from(&both[..]);
    wipe(&mut both);
    wipe(&mut mlkem);
    wipe(&mut x25519);
    secret
}

impl SupportedKxGroup for Hybrid {
    /// The client's side: a key pair of each kind.
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let (x25519, x25519_public) = x25519_key()?;
        let mlkem = mlkem::DecapsKey::generate(random()?);
        let mut share = [0u8; CLIENT_SHARE];
        share[..mlkem::ENCAPS_KEY].copy_from_slice(mlkem.encaps_key());
        share[mlkem::ENCAPS_KEY..].copy_from_slice(&x25519_public);
        Ok(Box::new(Active {
            x25519,
            mlkem,
            share,
        }))
    }

    /// The server's side, in one step: encapsulate to the client's ML-KEM
    /// key, and X25519 with its public key.
    fn start_and_complete(&self, peer: &[u8]) -> Result<CompletedKeyExchange, Error> {
        if peer.len() != CLIENT_SHARE {
            return Err(invalid_share());
        }
        let (encaps_key, peer_x25519) = peer.split_at(mlkem::ENCAPS_KEY);
        let (ciphertext, mlkem_secret) =
            mlkem::encapsulate(encaps_key, random()?).ok_or_else(invalid_share)?;
        let (x25519_public, x25519_secret) = x25519_server(peer_x25519)?;
        let mut share = Vec::with_capacity(SERVER_SHARE);
        share.extend_from_slice(&ciphertext);
        share.extend_from_slice(&x25519_public);
        Ok(CompletedKeyExchange {
            group: self.name(),
            pub_key: share,
            secret: joined(mlkem_secret, x25519_secret),
        })
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }

    /// TLS 1.3 only: the group is not defined for TLS 1.2.
    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        version == ProtocolVersion::TLSv1_3
    }
}

/// A client's half-done exchange: both private keys, until the server
/// answers.
struct Active {
    x25519: X25519Key,
    mlkem: Box<mlkem::DecapsKey>,
    share: [u8; CLIENT_SHARE],
}

impl ActiveKeyExchange for Active {
    fn complete(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, Error> {
        if peer.len() != SERVER_SHARE {
            return Err(invalid_share());
        }
        let (ciphertext, peer_x25519) = peer.split_at(mlkem::CIPHERTEXT);
        let ciphertext = ciphertext.try_into().map_err(|_| invalid_share())?;
        let mlkem_secret = self.mlkem.decapsulate(ciphertext);
        let x25519_secret = x25519_agree(self.x25519, peer_x25519)?;
        Ok(joined(mlkem_secret, x25519_secret))
    }

    /// The X25519 half is also sent as a key share of its own, so a server
    /// without this group answers at once instead of asking again.
    fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
        Some((NamedGroup::X25519, &self.share[mlkem::ENCAPS_KEY..]))
    }

    fn complete_hybrid_component(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, Error> {
        let mut secret = x25519_agree(self.x25519, peer)?;
        let shared = SharedSecret::from(&secret[..]);
        wipe(&mut secret);
        Ok(shared)
    }

    fn pub_key(&self) -> &[u8] {
        &self.share
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }
}

/// SecP384r1MLKEM1024 (draft-ietf-tls-ecdhe-mlkem, codepoint 0x11ED) on
/// this crate's P-384 and ML-KEM-1024: the hybrid for peers that ask for
/// the larger parameters (NSA's CNSA 2.0 names ML-KEM-1024 and P-384).
/// Offered after X25519MLKEM768, so a client still sends that group's
/// share first; a server takes this one when a client sends it.
#[derive(Debug)]
pub(crate) struct HybridP384;

pub(crate) static SECP384R1MLKEM1024: HybridP384 = HybridP384;

/// The secret of SecP384r1MLKEM1024: the ECDH secret (the x coordinate of
/// the shared point), then ML-KEM's: the curve's half comes first in this
/// group, unlike X25519MLKEM768.
fn joined_p384(mut ecdh: [u8; 48], mut mlkem: [u8; mlkem::SHARED]) -> SharedSecret {
    let mut both = [0u8; 48 + mlkem::SHARED];
    both[..48].copy_from_slice(&ecdh);
    both[48..].copy_from_slice(&mlkem);
    let secret = SharedSecret::from(&both[..]);
    wipe(&mut both);
    wipe(&mut ecdh);
    wipe(&mut mlkem);
    secret
}

impl SupportedKxGroup for HybridP384 {
    /// The client's side: a key pair of each kind.
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let key = p384_key()?;
        let mlkem = mlkem::DecapsKey1024::generate(random()?);
        let mut share = Box::new([0u8; CLIENT_SHARE_1024]);
        share[..P384_POINT].copy_from_slice(&key.public_key());
        share[P384_POINT..].copy_from_slice(mlkem.encaps_key());
        Ok(Box::new(ActiveP384 { key, mlkem, share }))
    }

    /// The server's side, in one step: encapsulate to the client's ML-KEM
    /// key (refused unless every coefficient is below q, FIPS 203 7.2),
    /// and ECDH with its point (refused unless on the curve), with one
    /// inversion for the server's public key and the shared point.
    fn start_and_complete(&self, peer: &[u8]) -> Result<CompletedKeyExchange, Error> {
        if peer.len() != CLIENT_SHARE_1024 {
            return Err(invalid_share());
        }
        let (point, encaps_key) = peer.split_at(P384_POINT);
        let (ciphertext, mlkem_secret) =
            mlkem::encapsulate1024(encaps_key, random()?).ok_or_else(invalid_share)?;
        let key = p384_key()?;
        let (public, ecdh_secret) = key.public_key_and_agree(point).ok_or_else(invalid_share)?;
        let mut share = Vec::with_capacity(SERVER_SHARE_1024);
        share.extend_from_slice(&public);
        share.extend_from_slice(&ciphertext);
        Ok(CompletedKeyExchange {
            group: self.name(),
            pub_key: share,
            secret: joined_p384(ecdh_secret, mlkem_secret),
        })
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::secp384r1MLKEM1024
    }

    /// TLS 1.3 only: the group is not defined for TLS 1.2.
    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        version == ProtocolVersion::TLSv1_3
    }
}

/// A client's half-done SecP384r1MLKEM1024 exchange.
struct ActiveP384 {
    key: p384::secret::SecretKey,
    mlkem: Box<mlkem::DecapsKey1024>,
    share: Box<[u8; CLIENT_SHARE_1024]>,
}

impl ActiveKeyExchange for ActiveP384 {
    fn complete(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, Error> {
        if peer.len() != SERVER_SHARE_1024 {
            return Err(invalid_share());
        }
        let (point, ciphertext) = peer.split_at(P384_POINT);
        let ciphertext = ciphertext.try_into().map_err(|_| invalid_share())?;
        let ecdh_secret = self.key.agree(point).ok_or_else(invalid_share)?;
        let mlkem_secret = self.mlkem.decapsulate(ciphertext);
        Ok(joined_p384(ecdh_secret, mlkem_secret))
    }

    /// The P-384 half, should a client put this group first and secp384r1
    /// among its groups: rustls then sends it as a key share of its own.
    fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
        Some((NamedGroup::secp384r1, &self.share[..P384_POINT]))
    }

    fn complete_hybrid_component(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, Error> {
        let mut secret = self.key.agree(peer).ok_or_else(invalid_share)?;
        let shared = SharedSecret::from(&secret[..]);
        wipe(&mut secret);
        Ok(shared)
    }

    fn pub_key(&self) -> &[u8] {
        &self.share[..]
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::secp384r1MLKEM1024
    }
}

/// Plain X25519 (RFC 8446 and RFC 8422), on this crate's X25519, for TLS
/// 1.3 and 1.2: what *ring*'s group does, with the same refusals.
#[derive(Debug)]
pub(crate) struct OwnX25519;

pub(crate) static X25519_GROUP: OwnX25519 = OwnX25519;

impl SupportedKxGroup for OwnX25519 {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let (key, public) = x25519_key()?;
        Ok(Box::new(ActiveX25519 { key, public }))
    }

    /// The server's side, in one step.
    fn start_and_complete(&self, peer: &[u8]) -> Result<CompletedKeyExchange, Error> {
        let (public, mut secret) = x25519_server(peer)?;
        let shared = SharedSecret::from(&secret[..]);
        wipe(&mut secret);
        Ok(CompletedKeyExchange {
            group: self.name(),
            pub_key: public.to_vec(),
            secret: shared,
        })
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::X25519
    }
}

/// One side's X25519 key pair, until the peer's public key comes.
struct ActiveX25519 {
    key: X25519Key,
    public: [u8; X25519_LEN],
}

impl ActiveKeyExchange for ActiveX25519 {
    fn complete(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, Error> {
        let mut secret = x25519_agree(self.key, peer)?;
        let shared = SharedSecret::from(&secret[..]);
        wipe(&mut secret);
        Ok(shared)
    }

    fn pub_key(&self) -> &[u8] {
        &self.public
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::X25519
    }
}

/// For the fuzz target and the tests: `input` as the key share a peer
/// sends, to a server and to a client, and as changes to the share of an
/// honest server. Never panics. A server takes a share only when it has
/// the length of one, every coefficient of its ML-KEM key is below q and
/// X25519 takes its public key; a client always arrives at a secret for a
/// share of the right length that X25519 takes, and at the server's
/// ML-KEM secret only when the ciphertext is the one the server sent.
// giong-quic keeps a copy and no fuzz target for it: giong-tls' covers
// both.
#[cfg(any(test, fuzzing))]
#[cfg_attr(fuzzing, allow(dead_code))]
pub fn check_key_shares(input: &[u8]) {
    let x25519_takes = |public: &[u8]| {
        let (key, _) = x25519_key().expect("a key");
        x25519_agree(key, public).is_ok()
    };

    // To a server.
    let coefficients = mlkem::ENCAPS_KEY - 32;
    let well_formed = input.len() == CLIENT_SHARE
        && input[..coefficients].chunks_exact(3).all(|c| {
            let low = u16::from(c[0]) | (u16::from(c[1] & 0x0f) << 8);
            let high = u16::from(c[1] >> 4) | (u16::from(c[2]) << 4);
            low < 3329 && high < 3329
        })
        && x25519_takes(&input[mlkem::ENCAPS_KEY..]);
    match X25519MLKEM768.start_and_complete(input) {
        Ok(done) => {
            assert!(well_formed, "a server took a malformed key share");
            assert_eq!(done.group, NamedGroup::X25519MLKEM768);
            assert_eq!(done.pub_key.len(), SERVER_SHARE);
            assert_eq!(done.secret.secret_bytes().len(), 64);
        }
        Err(_) => assert!(!well_formed, "a server refused a well-formed key share"),
    }

    // To a client.
    let client = X25519MLKEM768.start().expect("a key pair");
    let well_formed = input.len() == SERVER_SHARE && x25519_takes(&input[mlkem::CIPHERTEXT..]);
    match client.complete(input) {
        Ok(secret) => {
            assert!(well_formed, "a client took a malformed key share");
            assert_eq!(secret.secret_bytes().len(), 64);
        }
        Err(_) => assert!(!well_formed, "a client refused a well-formed key share"),
    }

    // An honest exchange, the server's share changed on its way: every
    // three bytes of the input change one byte of it.
    let client = X25519MLKEM768.start().expect("a key pair");
    let server = X25519MLKEM768
        .start_and_complete(client.pub_key())
        .expect("an honest client's share");
    let mut share = server.pub_key.clone();
    for change in input.chunks_exact(3) {
        let at = usize::from(u16::from_le_bytes([change[0], change[1]])) % SERVER_SHARE;
        share[at] ^= change[2];
    }
    let same = share == server.pub_key;
    let same_ciphertext = share[..mlkem::CIPHERTEXT] == server.pub_key[..mlkem::CIPHERTEXT];
    match client.complete(&share) {
        Ok(secret) => {
            let (ours, theirs) = (secret.secret_bytes(), server.secret.secret_bytes());
            assert_eq!(
                ours[..mlkem::SHARED] == theirs[..mlkem::SHARED],
                same_ciphertext,
                "the ML-KEM secrets agree only for the ciphertext that was sent"
            );
            assert!(
                !same || ours == theirs,
                "an unchanged share, another secret"
            );
        }
        // X25519 refused its half: a point of small order now.
        Err(_) => assert!(!same, "an honest server's share was refused"),
    }
    check_key_shares_1024(input);
}

/// [`check_key_shares`] for SecP384r1MLKEM1024: a server takes a share
/// only when it has the length of one, its P-384 point is on the curve and
/// every coefficient of its ML-KEM-1024 key is below q; a client only a
/// share of the right length whose point is on the curve, and arrives at
/// the server's ML-KEM secret only for the ciphertext the server sent.
#[cfg(any(test, fuzzing))]
fn check_key_shares_1024(input: &[u8]) {
    let p384_takes = |point: &[u8]| p384_key().expect("a key").agree(point).is_some();
    let coefficients_below_q = |key: &[u8]| {
        key[..mlkem::ENCAPS_KEY_1024 - 32].chunks_exact(3).all(|c| {
            let low = u16::from(c[0]) | (u16::from(c[1] & 0x0f) << 8);
            let high = u16::from(c[1] >> 4) | (u16::from(c[2]) << 4);
            low < 3329 && high < 3329
        })
    };

    // To a server. Most inputs have the wrong length: the shares are
    // also tried cut or padded to the right one.
    let mut padded = input.to_vec();
    padded.resize(CLIENT_SHARE_1024, 0);
    for share in [input, &padded[..]] {
        let well_formed = share.len() == CLIENT_SHARE_1024
            && p384_takes(&share[..P384_POINT])
            && coefficients_below_q(&share[P384_POINT..]);
        match SECP384R1MLKEM1024.start_and_complete(share) {
            Ok(done) => {
                assert!(well_formed, "a server took a malformed key share");
                assert_eq!(done.group, NamedGroup::secp384r1MLKEM1024);
                assert_eq!(done.pub_key.len(), SERVER_SHARE_1024);
                assert_eq!(done.secret.secret_bytes().len(), 80);
            }
            Err(_) => assert!(!well_formed, "a server refused a well-formed key share"),
        }
    }

    // To a client.
    for share in [input, &padded[..]] {
        let client = SECP384R1MLKEM1024.start().expect("a key pair");
        assert_eq!(client.pub_key().len(), CLIENT_SHARE_1024);
        let well_formed = share.len() == SERVER_SHARE_1024 && p384_takes(&share[..P384_POINT]);
        match client.complete(share) {
            Ok(secret) => {
                assert!(well_formed, "a client took a malformed key share");
                assert_eq!(secret.secret_bytes().len(), 80);
            }
            Err(_) => assert!(!well_formed, "a client refused a well-formed key share"),
        }
    }

    // An honest exchange, the server's share changed on its way.
    let client = SECP384R1MLKEM1024.start().expect("a key pair");
    let server = SECP384R1MLKEM1024
        .start_and_complete(client.pub_key())
        .expect("an honest client's share");
    let mut share = server.pub_key.clone();
    for change in input.chunks_exact(3) {
        let at = usize::from(u16::from_le_bytes([change[0], change[1]])) % SERVER_SHARE_1024;
        share[at] ^= change[2];
    }
    let same = share == server.pub_key;
    let same_point = share[..P384_POINT] == server.pub_key[..P384_POINT];
    let same_ciphertext = share[P384_POINT..] == server.pub_key[P384_POINT..];
    match client.complete(&share) {
        Ok(secret) => {
            let (ours, theirs) = (secret.secret_bytes(), server.secret.secret_bytes());
            assert_eq!(
                ours[48..] == theirs[48..],
                same_ciphertext,
                "the ML-KEM secrets agree only for the ciphertext that was sent"
            );
            assert!(!same_point || ours[..48] == theirs[..48]);
            assert!(
                !same || ours == theirs,
                "an unchanged share, another secret"
            );
        }
        // The point is no longer on the curve.
        Err(_) => assert!(!same_point, "an honest server's point was refused"),
    }
}

/// For the fuzz target that compares this ML-KEM-768 with another
/// implementation, byte for byte: the three algorithms of FIPS 203 with
/// their randomness given (KeyGen_internal, Encaps_internal,
/// Decaps_internal).
// As with `check_key_shares`, giong-quic's copy is not used.
#[cfg(fuzzing)]
#[allow(dead_code)]
pub mod mlkem768 {
    use super::mlkem;

    /// A decapsulation key.
    pub struct Key(Box<mlkem::DecapsKey>);

    /// The key pair of 64 random bytes (`d` then `z`).
    pub fn generate(seed: [u8; 64]) -> Key {
        Key(mlkem::DecapsKey::generate(seed))
    }

    impl Key {
        /// The 1,184 bytes of the encapsulation key.
        pub fn encaps_key(&self) -> &[u8] {
            self.0.encaps_key()
        }

        /// The 2,400 bytes of the decapsulation key, as FIPS 203 lays
        /// them out.
        pub fn to_bytes(&self) -> Vec<u8> {
            self.0.to_bytes()
        }

        /// The secret of a ciphertext of 1,088 bytes.
        pub fn decapsulate(&self, ciphertext: &[u8; 1088]) -> [u8; 32] {
            self.0.decapsulate(ciphertext)
        }
    }

    /// Runs `f` with the code for any processor, whatever this one has:
    /// the target runs every input through both.
    pub fn portable<R>(f: impl FnOnce() -> R) -> R {
        super::portable(f)
    }

    /// A ciphertext for the key and its secret, from the 32 random bytes
    /// `m`; `None` when the key is not one (the length and modulus checks).
    pub fn encapsulate(encaps_key: &[u8], m: [u8; 32]) -> Option<([u8; 1088], [u8; 32])> {
        mlkem::encapsulate(encaps_key, m)
    }
}

/// The same for ML-KEM-1024, the half of SecP384r1MLKEM1024.
#[cfg(fuzzing)]
#[allow(dead_code)]
pub mod mlkem1024 {
    use super::mlkem;

    /// A decapsulation key.
    pub struct Key(Box<mlkem::DecapsKey1024>);

    /// The key pair of 64 random bytes (`d` then `z`).
    pub fn generate(seed: [u8; 64]) -> Key {
        Key(mlkem::DecapsKey1024::generate(seed))
    }

    impl Key {
        /// The 1,568 bytes of the encapsulation key.
        pub fn encaps_key(&self) -> &[u8] {
            self.0.encaps_key()
        }

        /// The 3,168 bytes of the decapsulation key, as FIPS 203 lays
        /// them out.
        pub fn to_bytes(&self) -> Vec<u8> {
            self.0.to_bytes()
        }

        /// The secret of a ciphertext of 1,568 bytes.
        pub fn decapsulate(&self, ciphertext: &[u8; 1568]) -> [u8; 32] {
            self.0.decapsulate(ciphertext)
        }
    }

    /// Runs `f` with the code for any processor.
    pub fn portable<R>(f: impl FnOnce() -> R) -> R {
        super::portable(f)
    }

    /// A ciphertext for the key and its secret, from the 32 random bytes
    /// `m`; `None` when the key is not one.
    pub fn encapsulate(encaps_key: &[u8], m: [u8; 32]) -> Option<([u8; 1568], [u8; 32])> {
        mlkem::encapsulate1024(encaps_key, m)
    }
}

/// For the fuzz target that compares this X25519 with *ring*'s: the
/// public key of a secret and the secret two keys share.
// As with `check_key_shares`, giong-quic's copy is not used.
#[cfg(fuzzing)]
#[allow(dead_code)]
pub mod x25519_fuzz {
    /// X25519(secret, 9).
    pub fn public_key(secret: &[u8; 32]) -> [u8; 32] {
        super::x25519::public_key(secret)
    }

    /// X25519(secret, peer); `None` for a peer key that is not 32 bytes
    /// or a shared secret of zeros.
    pub fn agree(secret: &[u8; 32], peer: &[u8]) -> Option<[u8; 32]> {
        super::x25519::agree(secret, peer)
    }

    /// Both, with one inversion: what a server runs.
    pub fn public_key_and_agree(secret: &[u8; 32], peer: &[u8]) -> Option<([u8; 32], [u8; 32])> {
        super::x25519::public_key_and_agree(secret, peer)
    }

    /// Runs `f` with the code for any processor, whatever this one has.
    pub fn portable<R>(f: impl FnOnce() -> R) -> R {
        super::portable(f)
    }
}

/// What the fuzz target `p384_reference` compares with *ring*: ECDSA
/// verification on P-384 of a digest.
// As with `check_key_shares`, giong-quic's copy is not used.
#[cfg(fuzzing)]
#[allow(dead_code)]
pub mod p384_verify {
    /// Whether `signature` (DER) signs the message whose hash is `digest`
    /// under `public_key` (an uncompressed point).
    pub fn verify(public_key: &[u8], digest: &[u8], signature: &[u8]) -> bool {
        super::p384::verify(public_key, digest, signature)
    }

    /// Runs `f` with the code for any processor, whatever this one has.
    pub fn portable<R>(f: impl FnOnce() -> R) -> R {
        super::portable(f)
    }
}

/// What the fuzz target `p384_private_key` reads: P-384 private keys in
/// PKCS#8 and SEC 1, and what a loaded key signs.
// As with `check_key_shares`, giong-quic's copy is not used.
#[cfg(fuzzing)]
#[allow(dead_code)]
pub mod p384_signing {
    use super::p384::secret;

    /// A loaded key.
    pub struct Key(secret::SecretKey);

    impl Key {
        /// Its public key, 0x04 || x || y.
        pub fn public_key(&self) -> [u8; 97] {
            self.0.public_key()
        }

        /// A DER signature of the message whose hash is `digest`.
        pub fn sign(&self, digest: &[u8], entropy: &[u8; 32]) -> Option<Vec<u8>> {
            let (r, s) = self.0.sign(digest, entropy)?;
            Some(secret::encode_signature(&r, &s))
        }
    }

    /// As the key provider reads a PKCS#8 key: `None` if not P-384.
    pub fn from_pkcs8(der: &[u8]) -> Option<Result<Key, &'static str>> {
        secret::from_pkcs8(der).map(|r| r.map(Key))
    }

    /// As the key provider reads a SEC 1 key: `None` if not P-384.
    pub fn from_sec1(der: &[u8]) -> Option<Result<Key, &'static str>> {
        secret::from_sec1(der).map(|r| r.map(Key))
    }
}

/// For the fuzz target that compares this ML-DSA verification with
/// another implementation: ML-DSA.Verify for a parameter set by its
/// number (44, 65 or 87).
// As with `check_key_shares`, giong-quic's copy is not used.
#[cfg(fuzzing)]
#[allow(dead_code)]
pub mod mldsa_verify {
    use super::mldsa;

    /// Whether `signature` signs `message` with `context` under
    /// `public_key`, in parameter set `set`.
    pub fn verify(
        set: u16,
        public_key: &[u8],
        message: &[u8],
        context: &[u8],
        signature: &[u8],
    ) -> bool {
        let params = match set {
            44 => &mldsa::ML_DSA_44,
            65 => &mldsa::ML_DSA_65,
            87 => &mldsa::ML_DSA_87,
            _ => panic!("no parameter set {set}"),
        };
        mldsa::verify(params, public_key, message, context, signature)
    }

    /// Runs `f` with the code for any processor, whatever this one has:
    /// the target runs every input through both.
    pub fn portable<R>(f: impl FnOnce() -> R) -> R {
        super::portable(f)
    }
}

/// For the fuzz targets that compare this ML-DSA key generation and
/// signing with another implementation, and read PKCS#8 private keys: the
/// functions of [`mldsa_sign`] for a parameter set by its number (44, 65
/// or 87).
// As with `check_key_shares`, giong-quic's copy is not used.
#[cfg(fuzzing)]
#[allow(dead_code)]
pub mod mldsa_signing {
    use super::{mldsa, mldsa_sign};

    fn params(set: u16) -> &'static mldsa::Params {
        match set {
            44 => &mldsa::ML_DSA_44,
            65 => &mldsa::ML_DSA_65,
            87 => &mldsa::ML_DSA_87,
            _ => panic!("no parameter set {set}"),
        }
    }

    /// The public key and the expanded private key of a 32-byte seed.
    pub fn generate(set: u16, seed: &[u8; 32]) -> (Vec<u8>, Vec<u8>) {
        let (public, secret) = mldsa_sign::generate(params(set), seed);
        (public, secret.to_vec())
    }

    /// The key an expanded private key holds, as its public key and a
    /// signer: `None` when it is not a valid one.
    pub fn load(set: u16, secret: &[u8]) -> Option<Key> {
        mldsa_sign::SigningKey::from_expanded(params(set), secret).map(Key)
    }

    /// A private key in PKCS#8 form: `None` when it is not ML-DSA,
    /// `Some(Err)` when it is but cannot be used, else its parameter set's
    /// number and the key.
    pub fn from_pkcs8(der: &[u8]) -> Option<Result<(u16, Key), &'static str>> {
        mldsa_sign::from_pkcs8(der).map(|found| {
            found.map(|key| {
                let set = match key.params().public_key_len() {
                    1312 => 44,
                    1952 => 65,
                    _ => 87,
                };
                (set, Key(key))
            })
        })
    }

    /// A key ready to sign.
    pub struct Key(mldsa_sign::SigningKey);

    impl Key {
        /// The public key (pkEncode).
        pub fn public_key(&self) -> &[u8] {
            self.0.public_key()
        }

        /// ML-DSA.Sign with the randomness `rnd`: `None` for a context
        /// longer than 255 bytes.
        pub fn sign(&self, message: &[u8], context: &[u8], rnd: &[u8; 32]) -> Option<Vec<u8>> {
            self.0.sign(message, context, rnd)
        }
    }

    /// ML-DSA.Verify, to check a signature made here.
    pub fn verify(
        set: u16,
        public_key: &[u8],
        message: &[u8],
        context: &[u8],
        signature: &[u8],
    ) -> bool {
        mldsa::verify(params(set), public_key, message, context, signature)
    }

    /// Runs `f` with the code for any processor, whatever this one has.
    pub fn portable<R>(f: impl FnOnce() -> R) -> R {
        super::portable(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Client share, server share and secret have the sizes of RFC 10024,
    /// and both sides arrive at the same secret.
    #[test]
    fn both_sides_agree_with_the_sizes_of_the_rfc() {
        let client = X25519MLKEM768.start().unwrap();
        assert_eq!(client.group(), NamedGroup::X25519MLKEM768);
        assert_eq!(client.pub_key().len(), 1216);
        let (group, x25519) = client.hybrid_component().unwrap();
        assert_eq!(group, NamedGroup::X25519);
        assert_eq!(x25519, &client.pub_key()[1184..]);

        let server = X25519MLKEM768.start_and_complete(client.pub_key()).unwrap();
        assert_eq!(server.group, NamedGroup::X25519MLKEM768);
        assert_eq!(server.pub_key.len(), 1120);
        let secret = client.complete(&server.pub_key).unwrap();
        assert_eq!(secret.secret_bytes().len(), 64);
        assert_eq!(secret.secret_bytes(), server.secret.secret_bytes());

        // Another exchange gives another secret.
        let again = X25519MLKEM768.start().unwrap();
        let other = X25519MLKEM768.start_and_complete(again.pub_key()).unwrap();
        assert_ne!(other.secret.secret_bytes(), server.secret.secret_bytes());
    }

    /// A server without the group answers the X25519 share alone, and the
    /// client completes with it.
    #[test]
    fn the_x25519_share_alone_completes_a_classical_exchange() {
        let client = X25519MLKEM768.start().unwrap();
        let (_, share) = client.hybrid_component().unwrap();
        let (key, public) = x25519_key().unwrap();
        let server = x25519_agree(key, share).unwrap();
        let secret = client.complete_hybrid_component(&public).unwrap();
        assert_eq!(secret.secret_bytes(), server);
    }

    fn refused<T>(result: Result<T, Error>) -> bool {
        matches!(
            result,
            Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))
        )
    }

    #[test]
    fn key_shares_that_are_not_key_shares_are_refused() {
        let client = X25519MLKEM768.start().unwrap();
        let good = client.pub_key().to_vec();
        // The wrong length, either way.
        for len in [0, 32, 1184, 1215, 1217, 4096] {
            let mut share = good.clone();
            share.resize(len, 0);
            assert!(refused(X25519MLKEM768.start_and_complete(&share)), "{len}");
        }
        // An ML-KEM coefficient that is not below q.
        let mut share = good.clone();
        share[0] = 0xff;
        share[1] |= 0x0f;
        assert!(refused(X25519MLKEM768.start_and_complete(&share)));
        // An X25519 point of small order: the shared secret would be zeros.
        let mut share = good.clone();
        share[1184..].fill(0);
        assert!(refused(X25519MLKEM768.start_and_complete(&share)));

        // The same from a server.
        let server = X25519MLKEM768.start_and_complete(&good).unwrap().pub_key;
        for len in [0, 32, 1088, 1119, 1121, 1216] {
            let mut share = server.clone();
            share.resize(len, 0);
            let client = X25519MLKEM768.start().unwrap();
            assert!(refused(client.complete(&share)), "{len}");
        }
        let mut share = server.clone();
        share[1088..].fill(0);
        assert!(refused(X25519MLKEM768.start().unwrap().complete(&share)));
        let fresh = X25519MLKEM768.start().unwrap();
        assert!(refused(fresh.complete_hybrid_component(&[0; 32])));
        let fresh = X25519MLKEM768.start().unwrap();
        assert!(refused(fresh.complete_hybrid_component(&[1; 31])));
    }

    /// A server's ML-KEM ciphertext changed on the way gives the client
    /// another secret, never an error that says which half failed.
    #[test]
    fn a_changed_ciphertext_gives_another_secret() {
        let client = X25519MLKEM768.start().unwrap();
        let mut server = X25519MLKEM768.start_and_complete(client.pub_key()).unwrap();
        server.pub_key[100] ^= 1;
        let secret = client.complete(&server.pub_key).unwrap();
        assert_ne!(secret.secret_bytes(), server.secret.secret_bytes());
        // The X25519 half is untouched: only the ML-KEM half differs.
        assert_eq!(
            secret.secret_bytes()[32..],
            server.secret.secret_bytes()[32..]
        );
    }

    /// A ClientHello, from its handshake header on, with this list of groups
    /// between two other extensions; and where the list ends.
    fn hello_with(groups: &[u16]) -> (Vec<u8>, usize) {
        let mut hello = vec![1, 0, 0, 0, 3, 3];
        hello.extend_from_slice(&[7; 32]);
        hello.extend_from_slice(&[2, 9, 9]); // session id
        hello.extend_from_slice(&[0, 2, 0x13, 0x01]); // cipher suites
        hello.extend_from_slice(&[1, 0]); // compression methods
        let extensions = hello.len();
        // The length of all, and supported_versions.
        hello.extend_from_slice(&[0, 0, 0, 43, 0, 3, 2, 3, 4]);
        let len = (groups.len() * 2) as u16;
        hello.extend_from_slice(&[0, 10]);
        hello.extend_from_slice(&(len + 2).to_be_bytes());
        hello.extend_from_slice(&len.to_be_bytes());
        for group in groups {
            hello.extend_from_slice(&group.to_be_bytes());
        }
        let end = hello.len();
        hello.extend_from_slice(&[0, 23, 0, 0]);
        let all = (hello.len() - extensions - 2) as u16;
        hello[extensions..extensions + 2].copy_from_slice(&all.to_be_bytes());
        let len = (hello.len() - 4) as u16;
        hello[2..4].copy_from_slice(&len.to_be_bytes());
        (hello, end)
    }

    #[test]
    fn who_wants_a_fast_curve_is_told_by_the_first_group() {
        const GREASE: u16 = 0x2a2a;
        for (groups, wanted) in [
            // OpenSSL 3.0: X25519, secp256r1, X448, secp521r1, secp384r1.
            (&[0x1d, 0x17, 0x1e, 0x19, 0x18][..], true),
            // Browsers before the hybrids.
            (&[GREASE, 0x1d, 0x17, 0x18], true),
            (&[0x17, 0x18], true),
            (&[0x1d], true),
            // The client's order decides against a hybrid, too.
            (&[0x1d, 0x11ec], true),
            (&[0x11ec, 0x1d, 0x18], false),
            (&[0x11ed, 0x17], false),
            (&[0x18, 0x1d, 0x17], false),
            (&[0x19, 0x18, 0x17], false),
            (&[0x18], false),
            (&[0x19, 0x1e, 0x100], false),
            (&[], false),
        ] {
            let (hello, end) = hello_with(groups);
            assert_eq!(wants_fast_curve(&hello), wanted, "{groups:x?}");
            // As much of it as arrived, down to nothing.
            for cut in 0..hello.len() {
                let known = wanted && cut >= end;
                assert_eq!(wants_fast_curve(&hello[..cut]), known, "{groups:x?} {cut}");
            }
        }
        // Another message, and lengths that point past the end.
        let (mut other, _) = hello_with(&[0x1d]);
        other[0] = 2;
        assert!(!wants_fast_curve(&other));
        for at in 38..other.len() {
            let (mut broken, _) = hello_with(&[0x1d]);
            broken[at] = 0xff;
            wants_fast_curve(&broken);
        }
    }

    #[test]
    fn a_client_sends_the_shares_of_one_hybrid_and_one_curve() {
        use rustls::crypto::ring::kx_group::{SECP256R1, X25519};
        let picked = |hint, groups: &[&'static dyn SupportedKxGroup]| {
            let picked = FirstShares.select_key_shares(hint, groups);
            let picks = |i: &usize| picked == picked.with(*i);
            (0..groups.len()).filter(picks).collect::<Vec<_>>()
        };
        let all: &[&'static dyn SupportedKxGroup] =
            &[&X25519MLKEM768, &SECP384R1MLKEM1024, X25519, SECP256R1];
        assert_eq!(picked(None, all), [0, 2]);
        assert_eq!(picked(None, &all[1..]), [0, 1]);
        assert_eq!(picked(None, &all[..2]), [0], "post-quantum-only");
        assert_eq!(picked(None, &all[2..]), [0], "classical");
        // What the server chose before, and nothing else.
        assert_eq!(picked(Some(3), all), [3]);
    }

    #[test]
    fn the_group_is_for_tls_1_3_only() {
        assert!(X25519MLKEM768.usable_for_version(ProtocolVersion::TLSv1_3));
        assert!(!X25519MLKEM768.usable_for_version(ProtocolVersion::TLSv1_2));
        assert!(X25519MLKEM768.ffdhe_group().is_none());
    }

    /// giong-tls and giong-quic keep identical copies of every file of
    /// src/pq, and neither has a file the other lacks.
    #[test]
    fn the_copies_in_giong_tls_and_giong_quic_are_the_same() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let files = |c: &str| -> Option<Vec<(String, String)>> {
            let dir = root.join(c).join("src/pq");
            let mut files = std::fs::read_dir(&dir)
                .ok()?
                .map(|entry| {
                    let path = entry.unwrap().path();
                    let name = path.file_name().unwrap().to_string_lossy().into_owned();
                    (name, std::fs::read_to_string(&path).unwrap())
                })
                .collect::<Vec<_>>();
            files.sort();
            Some(files)
        };
        let (Some(tls), Some(quic)) = (files("giong-tls"), files("giong-quic")) else {
            return; // a published crate, or a test binary run without the source tree
        };
        let names =
            |files: &[(String, String)]| files.iter().map(|f| f.0.clone()).collect::<Vec<_>>();
        assert_eq!(names(&tls), names(&quic), "src/pq holds different files");
        assert!(tls.iter().any(|f| f.0 == "mldsa.rs"));
        for ((file, a), (_, b)) in tls.iter().zip(&quic) {
            assert!(
                a == b,
                "src/pq/{file} differs between giong-tls and giong-quic"
            );
        }
    }

    #[test]
    fn wiping_leaves_zeros() {
        let mut bytes = [7u8; 40];
        wipe(&mut bytes);
        assert_eq!(bytes, [0; 40]);
        let mut words = [u64::MAX; 5];
        wipe(&mut words);
        assert_eq!(words, [0; 5]);
        // Every start and length around the boundaries of eight bytes:
        // all of the slice, and nothing next to it.
        for start in 0..9 {
            for len in 0..40 {
                let mut bytes = [7u8; 64];
                wipe(&mut bytes[start..start + len]);
                for (at, byte) in bytes.iter().enumerate() {
                    let inside = (start..start + len).contains(&at);
                    assert_eq!(*byte, if inside { 0 } else { 7 }, "{start} {len} {at}");
                }
                let mut numbers = [-3i16; 64];
                wipe(&mut numbers[start..start + len]);
                for (at, number) in numbers.iter().enumerate() {
                    let inside = (start..start + len).contains(&at);
                    assert_eq!(*number, if inside { 0 } else { -3 }, "{start} {len} {at}");
                }
            }
        }
    }

    /// What the fuzz target checks holds for shares of every kind: none,
    /// noise of every length near the real ones, and honest ones.
    #[test]
    fn the_checks_of_the_fuzz_target_hold() {
        let mut state = 0x9e37_79b9_u32;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        };
        check_key_shares(&[]);
        for len in [
            1,
            3,
            32,
            96,
            SERVER_SHARE - 1,
            SERVER_SHARE,
            CLIENT_SHARE,
            CLIENT_SHARE + 1,
        ] {
            for _ in 0..4 {
                let noise: Vec<u8> = (0..len).map(|_| next()).collect();
                check_key_shares(&noise);
                // Noise with coefficients below q: a key a server takes.
                let low: Vec<u8> = noise.iter().map(|b| b & 0x77).collect();
                check_key_shares(&low);
            }
        }
        let client = X25519MLKEM768.start().unwrap();
        check_key_shares(client.pub_key());
        let server = X25519MLKEM768.start_and_complete(client.pub_key()).unwrap();
        check_key_shares(&server.pub_key);

        // SecP384r1MLKEM1024: honest shares, then each half spoilt.
        let client = SECP384R1MLKEM1024.start().unwrap();
        check_key_shares(client.pub_key());
        let server = SECP384R1MLKEM1024
            .start_and_complete(client.pub_key())
            .unwrap();
        check_key_shares(&server.pub_key);
        let mut off_curve = client.pub_key().to_vec();
        off_curve[50] ^= 1;
        check_key_shares(&off_curve);
        assert!(SECP384R1MLKEM1024.start_and_complete(&off_curve).is_err());
        let mut compressed = client.pub_key().to_vec();
        compressed[0] = 0x02;
        assert!(SECP384R1MLKEM1024.start_and_complete(&compressed).is_err());
        let mut not_below_q = client.pub_key().to_vec();
        not_below_q[P384_POINT] = 0xff;
        not_below_q[P384_POINT + 1] |= 0x0f;
        check_key_shares(&not_below_q);
        assert!(SECP384R1MLKEM1024.start_and_complete(&not_below_q).is_err());
        let mut noise_key = client.pub_key().to_vec();
        for b in &mut noise_key[P384_POINT..] {
            *b = next() & 0x77;
        }
        check_key_shares(&noise_key);
        assert!(SECP384R1MLKEM1024.start_and_complete(&noise_key).is_ok());
        assert!(SECP384R1MLKEM1024
            .start_and_complete(&client.pub_key()[..CLIENT_SHARE_1024 - 1])
            .is_err());
        // The two hybrids' shares are not each other's.
        assert!(X25519MLKEM768.start_and_complete(client.pub_key()).is_err());
        assert_eq!((CLIENT_SHARE_1024, SERVER_SHARE_1024), (1665, 1665));
    }

    /// Both sides of SecP384r1MLKEM1024 arrive at the same 80 bytes: the
    /// P-384 secret, then the ML-KEM-1024 one.
    #[test]
    fn both_sides_of_the_p384_hybrid_agree() {
        for _ in 0..10 {
            let client = SECP384R1MLKEM1024.start().unwrap();
            assert_eq!(client.group(), NamedGroup::from(0x11ed));
            let server = SECP384R1MLKEM1024
                .start_and_complete(client.pub_key())
                .unwrap();
            let theirs = server.secret.secret_bytes().to_vec();
            let ours = client.complete(&server.pub_key).unwrap();
            assert_eq!(ours.secret_bytes(), &theirs[..]);
            assert_eq!(theirs.len(), 80);
        }
        assert!(!SECP384R1MLKEM1024.usable_for_version(ProtocolVersion::TLSv1_2));
    }
}
