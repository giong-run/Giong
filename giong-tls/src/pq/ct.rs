//! Checks that ML-KEM-768, SHA-3, ML-DSA's key generation, key loading
//! and signing, X25519, and P-384's key generation, ECDH and signing, as
//! compiled, never branch on a secret and never use one to choose a memory
//! address: the two ways a secret reaches the time an operation takes on
//! today's processors. ML-DSA and P-384 verification handle nothing secret
//! and are not checked.
//!
//! The method is ctgrind's (Adam Langley, 2010), the one BoringSSL runs:
//! under Valgrind's memcheck the secret inputs are marked *undefined*, as
//! if never written. Memcheck follows undefinedness through every
//! instruction of the compiled program and reports a conditional jump, or
//! an address, computed from an undefined value. Arithmetic on a secret is
//! allowed; deciding on one is not. A conditional move (`cmov`, `csel`) on
//! a secret is not reported: it takes the same time either way, and LLVM
//! makes them from selects by masks (P-384's reductions on x86-64). Where
//! LLVM could prove a mask is all ones or zero and branched on it instead
//! (P-384's table lookups, and its reductions on aarch64), the mask goes
//! through `p384::barrier` first. A result that is public by design (a
//! ciphertext, the shared secret handed to the caller, a signature) is
//! marked defined again before the test looks at it, and
//! inside the code only [`public`] does that, at the places a comment
//! there justifies (for ML-DSA, the list at the top of `mldsa_sign.rs`).
//!
//! Each check runs both copies of the code: the one compiled for AVX2
//! (which Valgrind runs where the processor has it) and the one for any
//! processor. P-384's copy for BMI2 and ADX is the exception: Valgrind
//! hides ADX from the program, so only the code for any processor runs
//! here; the other differs only in the field product, inline assembly
//! without a branch (`p384_field.rs`), around the same selects.
//!
//! What it does not see: an instruction whose time depends on its operands
//! (a division: `scripts/ct.sh` looks for those in the compiled functions),
//! and anything in *ring* (the AEAD), which is checked upstream.
//!
//! The tests do nothing useful outside Valgrind and say so; run them with
//! `scripts/ct.sh`, which builds them with the release profile (what users
//! run) and fails on any report. Two planted bugs, a branch and a table
//! lookup on a secret, prove each run can see what it looks for.
//!
//! giong-tls and giong-quic each keep an identical copy of this file.

/// Valgrind's client requests (valgrind.h, memcheck.h).
#[cfg(test)]
pub(crate) mod valgrind {
    const RUNNING_ON_VALGRIND: usize = 0x1001;
    const COUNT_ERRORS: usize = 0x1201;
    /// `VG_USERREQ_TOOL_BASE('M', 'C')`, memcheck's first request.
    const MEMCHECK: usize = (b'M' as usize) << 24 | (b'C' as usize) << 16;
    const MAKE_MEM_UNDEFINED: usize = MEMCHECK + 1;
    const MAKE_MEM_DEFINED: usize = MEMCHECK + 2;

    /// Valgrind's answer to `request`, or `default` when the program does
    /// not run under Valgrind (the instructions then change nothing).
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    #[inline(never)]
    fn request(default: usize, request: usize, arg1: usize, arg2: usize) -> usize {
        let args = [request, arg1, arg2, 0, 0, 0];
        let result;
        // SAFETY: the sequence Valgrind recognises (valgrind.h, amd64):
        // four rotations of rdi by 128 bits in all, which leave it as it
        // was, then `xchg rbx, rbx`, which changes nothing. Valgrind reads
        // the six words at rax and puts its answer in rdx.
        unsafe {
            core::arch::asm!(
                "rol rdi, 3",
                "rol rdi, 13",
                "rol rdi, 61",
                "rol rdi, 51",
                "xchg rbx, rbx",
                inout("rdx") default => result,
                in("rax") args.as_ptr(),
                inout("rdi") 0usize => _,
                options(nostack),
            );
        }
        result
    }

    /// The same for 64-bit Arm (valgrind.h, arm64).
    #[cfg(all(target_arch = "aarch64", not(miri)))]
    #[inline(never)]
    fn request(default: usize, request: usize, arg1: usize, arg2: usize) -> usize {
        let args = [request, arg1, arg2, 0, 0, 0];
        let result;
        // SAFETY: rotations of x12 by 128 bits in all and `orr x10, x10,
        // x10` change nothing; Valgrind reads the six words at x4 and puts
        // its answer in x3.
        unsafe {
            core::arch::asm!(
                "ror x12, x12, #3",
                "ror x12, x12, #13",
                "ror x12, x12, #51",
                "ror x12, x12, #61",
                "orr x10, x10, x10",
                inout("x3") default => result,
                in("x4") args.as_ptr(),
                inout("x12") 0usize => _,
                options(nostack),
            );
        }
        result
    }

    /// Elsewhere, and under Miri (which runs no inline assembly), Valgrind
    /// is not asked; the checks are skipped.
    #[cfg(any(miri, not(any(target_arch = "x86_64", target_arch = "aarch64"))))]
    fn request(default: usize, _: usize, _: usize, _: usize) -> usize {
        default
    }

    pub(crate) fn running() -> bool {
        request(0, RUNNING_ON_VALGRIND, 0, 0) != 0
    }

    /// The errors memcheck has reported so far.
    pub(crate) fn errors() -> usize {
        request(0, COUNT_ERRORS, 0, 0)
    }

    pub(crate) fn secret<T: ?Sized>(value: &T) {
        let len = core::mem::size_of_val(value);
        request(
            0,
            MAKE_MEM_UNDEFINED,
            value as *const T as *const u8 as usize,
            len,
        );
    }

    pub(crate) fn public<T: ?Sized>(value: &T) {
        let len = core::mem::size_of_val(value);
        request(
            0,
            MAKE_MEM_DEFINED,
            value as *const T as *const u8 as usize,
            len,
        );
    }
}

/// Marks `value` as public for the check: computed from a secret, but
/// published by the algorithm (and so free to decide on). Does nothing
/// outside the tests.
#[inline(always)]
pub(crate) fn public<T: ?Sized>(value: &T) {
    #[cfg(test)]
    valgrind::public(value);
    #[cfg(not(test))]
    let _ = value;
}

#[cfg(test)]
mod tests {
    use super::valgrind;
    use crate::pq::mldsa::{ML_DSA_44, ML_DSA_65, ML_DSA_87};
    use crate::pq::mldsa_sign::{generate, SigningKey};
    use crate::pq::mlkem::{self, DecapsKey, DecapsKey1024};
    use crate::pq::p384::secret::SecretKey;
    use crate::pq::sha3;
    use crate::pq::x25519;

    /// Runs `f` twice, with the AVX2 code where this processor runs it and
    /// with the code for any processor, and gives the reports memcheck made
    /// meanwhile, or `None` when the test runs outside Valgrind.
    fn reports(mut f: impl FnMut()) -> Option<usize> {
        if !valgrind::running() {
            eprintln!("not under Valgrind: nothing checked (run scripts/ct.sh)");
            return None;
        }
        let before = valgrind::errors();
        f();
        crate::pq::portable(&mut f);
        Some(valgrind::errors() - before)
    }

    fn seed(n: u8) -> [u8; 64] {
        std::array::from_fn(|i| (i as u8).wrapping_mul(29).wrapping_add(n))
    }

    /// Something the compiler cannot turn into arithmetic: a call it must
    /// not make unless the branch is taken.
    #[inline(never)]
    fn count_a_taken_branch() {
        static TAKEN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        TAKEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    #[test]
    fn a_planted_branch_on_a_secret_is_reported() {
        let found = reports(|| {
            let secret = std::hint::black_box([0x5bu8; 4]);
            valgrind::secret(&secret);
            for &b in &secret {
                if b & 1 == 1 {
                    count_a_taken_branch();
                }
            }
        });
        if let Some(found) = found {
            assert!(found > 0, "memcheck did not see a branch on a secret");
        }
    }

    #[test]
    fn a_planted_table_lookup_by_a_secret_is_reported() {
        let found = reports(|| {
            let table: [u8; 256] = std::array::from_fn(|i| i as u8 ^ 0x3c);
            let secret = std::hint::black_box([7u8; 4]);
            valgrind::secret(&secret);
            let mut sum = 0u8;
            for &b in &secret {
                sum = sum.wrapping_add(std::hint::black_box(&table)[usize::from(b)]);
            }
            // The sum is secret too: looking at it would be a third report.
            valgrind::public(&sum);
            std::hint::black_box(sum);
        });
        if let Some(found) = found {
            assert!(found > 0, "memcheck did not see a lookup by a secret");
        }
    }

    #[test]
    fn key_generation_decides_nothing_on_the_seed() {
        let found = reports(|| {
            let seed = seed(1);
            valgrind::secret(&seed);
            let key = DecapsKey::generate(seed);
            // The encapsulation key is what the peer is sent.
            valgrind::public(key.encaps_key());
            assert_eq!(key.encaps_key().len(), mlkem::ENCAPS_KEY);
            // And ML-KEM-1024, of SecP384r1MLKEM1024.
            let seed = self::seed(4);
            valgrind::secret(&seed);
            let key = DecapsKey1024::generate(seed);
            valgrind::public(key.encaps_key());
            assert_eq!(key.encaps_key().len(), mlkem::ENCAPS_KEY_1024);
        });
        assert_eq!(found.unwrap_or(0), 0, "see the reports above");
    }

    #[test]
    fn encapsulation_decides_nothing_on_its_randomness() {
        let key = DecapsKey::generate(seed(2));
        let key1024 = DecapsKey1024::generate(seed(5));
        let found = reports(|| {
            let m = std::hint::black_box([0xa5u8; 32]);
            valgrind::secret(&m);
            let (c, k) = mlkem::encapsulate(key.encaps_key(), m).expect("a key of our own");
            valgrind::public(&c);
            valgrind::public(&k);
            assert_eq!(key.decapsulate(&c), k);
            let m = std::hint::black_box([0x5au8; 32]);
            valgrind::secret(&m);
            let (c, k) = mlkem::encapsulate1024(key1024.encaps_key(), m).expect("a key of ours");
            valgrind::public(&c);
            valgrind::public(&k);
            assert_eq!(key1024.decapsulate(&c), k);
        });
        assert_eq!(found.unwrap_or(0), 0, "see the reports above");
    }

    #[test]
    fn decapsulation_decides_nothing_on_the_key_whatever_the_ciphertext() {
        let mut key = DecapsKey::generate(seed(3));
        let (c, k) = mlkem::encapsulate(key.encaps_key(), [9; 32]).expect("a key of our own");
        let mut changed = c;
        changed[17] ^= 1;
        let mut tail = c;
        tail[mlkem::CIPHERTEXT - 1] ^= 0x80;
        let found = reports(|| {
            key.mark_secret_for_tests();
            for (ciphertext, accepted) in [(c, true), (changed, false), (tail, false)] {
                let shared = key.decapsulate(&ciphertext);
                // The caller gets the secret; whether it is the agreed one
                // or the rejection's must not show in the time taken.
                valgrind::public(&shared);
                assert_eq!(shared == k, accepted);
            }
        });
        assert_eq!(found.unwrap_or(0), 0, "see the reports above");

        let mut key = DecapsKey1024::generate(seed(6));
        let (c, k) = mlkem::encapsulate1024(key.encaps_key(), [9; 32]).expect("a key of ours");
        let mut changed = c;
        changed[17] ^= 1;
        let mut tail = c;
        tail[mlkem::CIPHERTEXT_1024 - 1] ^= 0x80;
        let found = reports(|| {
            key.mark_secret_for_tests();
            for (ciphertext, accepted) in [(c, true), (changed, false), (tail, false)] {
                let shared = key.decapsulate(&ciphertext);
                valgrind::public(&shared);
                assert_eq!(shared == k, accepted);
            }
        });
        assert_eq!(found.unwrap_or(0), 0, "see the reports above");
    }

    #[test]
    fn sha3_decides_nothing_on_what_it_hashes() {
        let found = reports(|| {
            let message: [u8; 300] = std::array::from_fn(|i| (i * 7) as u8);
            valgrind::secret(&message);
            let mut a = sha3::sha3_256(&[&message]);
            let mut b = sha3::sha3_512(&[&message[..5], &message[5..]]);
            let mut c: [u8; 64] = sha3::shake256(&[&message]);
            let mut d = [0u8; 400];
            sha3::shake128(&[&message]).squeeze(&mut d);
            for out in [&mut a[..], &mut b[..], &mut c[..], &mut d[..]] {
                valgrind::public(out);
                assert!(out.iter().any(|&x| x != 0));
            }
        });
        assert_eq!(found.unwrap_or(0), 0, "see the reports above");
    }

    #[test]
    fn ml_dsa_key_generation_decides_nothing_on_the_seed() {
        for p in [&ML_DSA_44, &ML_DSA_65, &ML_DSA_87] {
            let found = reports(|| {
                let seed: [u8; 32] = std::array::from_fn(|i| i as u8 ^ 0x5a);
                valgrind::secret(&seed);
                let (public, secret) = generate(p, &seed);
                // The caller gets the private key, to keep secret.
                valgrind::public(&*secret);
                assert_eq!(public.len(), p.public_key_len());
                assert_eq!(secret.len(), p.secret_key_len());
            });
            assert_eq!(found.unwrap_or(0), 0, "see the reports above");
        }
    }

    #[test]
    fn ml_dsa_key_loading_decides_nothing_on_the_key() {
        for p in [&ML_DSA_44, &ML_DSA_65, &ML_DSA_87] {
            let (public, secret) = generate(p, &[0x33; 32]);
            let found = reports(|| {
                let mut expanded = secret.to_vec();
                // ρ (the first 32 bytes) is the public key's.
                valgrind::secret(&expanded[32..]);
                let key = SigningKey::from_expanded(p, &expanded).expect("a valid key");
                assert_eq!(key.public_key(), public);
                // A changed s1 is refused: on one bit decided at the end.
                expanded[200] ^= 0x24;
                valgrind::secret(&expanded[32..]);
                assert!(SigningKey::from_expanded(p, &expanded).is_none());
            });
            assert_eq!(found.unwrap_or(0), 0, "see the reports above");
        }
    }

    #[test]
    fn ml_dsa_signing_decides_nothing_on_the_key_or_its_randomness() {
        for p in [&ML_DSA_44, &ML_DSA_65, &ML_DSA_87] {
            let key = SigningKey::from_seed(p, &[0x44; 32]);
            let mut signatures = Vec::new();
            let found = reports(|| {
                key.mark_secret_for_tests();
                // Several messages: different numbers of rejected attempts.
                for m in 0..4u8 {
                    let rnd = std::hint::black_box([m ^ 0x6c; 32]);
                    valgrind::secret(&rnd);
                    let signature = key.sign(&[m; 50], b"", &rnd).expect("a short context");
                    valgrind::public(&*signature);
                    signatures.push(signature);
                }
            });
            assert_eq!(found.unwrap_or(0), 0, "see the reports above");
            // Checked outside, the verification inlined nowhere above.
            for (m, signature) in signatures.iter().enumerate() {
                let message = [m as u8 % 4; 50];
                assert!(crate::pq::mldsa::verify(
                    p,
                    key.public_key(),
                    &message,
                    b"",
                    signature
                ));
            }
        }
    }

    /// Runs `f` with each of X25519's codes that this processor, or
    /// Valgrind, can run: `x25519::Adx` too under Valgrind, which runs
    /// `adcx` and `adox` but hides them from `cpuid`.
    fn each_x25519(mut f: impl FnMut()) -> Option<usize> {
        let found = reports(&mut f)?;
        #[cfg(target_arch = "x86_64")]
        let found = found + reports(|| crate::pq::x25519::with_adx(&mut f))?;
        Some(found)
    }

    #[test]
    fn x25519_decides_nothing_on_the_private_key() {
        let found = each_x25519(|| {
            for n in 0..3u8 {
                let secret: [u8; 32] = std::array::from_fn(|i| (i as u8).wrapping_mul(37) ^ n);
                let secret = std::hint::black_box(secret);
                valgrind::secret(&secret);
                // What a key share sends.
                let public = x25519::public_key(&secret);
                valgrind::public(&public);
                let peer = x25519::public_key(&[n ^ 0x77; 32]);
                // The caller gets the shared secret.
                let shared = x25519::agree(&secret, &peer).expect("not a small-order point");
                valgrind::public(&shared);
                assert_ne!(shared, [0; 32]);
                // A server's side, with one inversion.
                let both = x25519::public_key_and_agree(&secret, &peer).expect("the same");
                valgrind::public(&both);
                assert_eq!(both, (public, shared));
            }
            // A point of small order: refused, on a flag made public.
            let secret = std::hint::black_box([0x21u8; 32]);
            valgrind::secret(&secret);
            assert!(x25519::agree(&secret, &[0; 32]).is_none());
            assert!(x25519::public_key_and_agree(&secret, &[0; 32]).is_none());
        });
        assert_eq!(found.unwrap_or(0), 0, "see the reports above");
    }

    #[test]
    fn p384_key_generation_and_ecdh_decide_nothing_on_the_key() {
        let peer = SecretKey::from_bytes(&[0x21; 48]).unwrap().public_key();
        let found = reports(|| {
            for n in 0..3u8 {
                let bytes = std::hint::black_box([0x3c ^ n; 48]);
                valgrind::secret(&bytes);
                let key = SecretKey::from_bytes(&bytes).expect("a key in range");
                // The public key is what the peer is sent.
                let public = key.public_key();
                assert_eq!(public[0], 4);
                let shared = key.agree(&peer).expect("a point on the curve");
                // The caller gets the shared secret.
                valgrind::public(&shared);
                assert!(shared.iter().any(|&b| b != 0));
            }
        });
        assert_eq!(found.unwrap_or(0), 0, "see the reports above");
    }

    #[test]
    fn p384_signing_decides_nothing_on_the_key_or_the_nonce() {
        let bytes = [0x5d; 48];
        let public = SecretKey::from_bytes(&bytes).unwrap().public_key();
        let mut signatures = Vec::new();
        let found = reports(|| {
            let secret = std::hint::black_box(bytes);
            valgrind::secret(&secret);
            let key = SecretKey::from_bytes(&secret).expect("a key in range");
            for m in 0..3u8 {
                let entropy = std::hint::black_box([m ^ 0x6c; 32]);
                valgrind::secret(&entropy);
                let digest = [m; 48];
                signatures.push((digest, key.sign(&digest, &entropy).expect("not zero")));
            }
        });
        assert_eq!(found.unwrap_or(0), 0, "see the reports above");
        for (digest, (r, s)) in signatures {
            let der = crate::pq::p384::secret::encode_signature(&r, &s);
            assert!(crate::pq::p384::verify(&public, &digest, &der));
        }
    }
}
