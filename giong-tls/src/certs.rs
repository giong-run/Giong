//! The server's certificates: one or several, chosen by the name the client
//! asks for (SNI), and replaceable while the server runs.

use std::fmt;
use std::io;
use std::path::Path;
use std::sync::{Arc, RwLock};

use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::SignatureScheme;

use crate::acme::Answer;
use crate::trust_anchors::{self, Anchors, Requested};
use crate::{bad_certificate_data, bad_key, mismatched_key, pem_certs, provider};

/// The certificates a [`TlsAcceptor`](crate::TlsAcceptor) presents: one
/// chain or several, and replaceable while the server runs.
///
/// Cheap to clone; clones share the same set. With several, each handshake
/// gets one valid for the name the client asked for through SNI: the first
/// whose key makes signatures the client can check, so a name can have an
/// ECDSA certificate and an RSA one for clients that know only that. A
/// client that sent no name, or one no certificate is valid for, gets the
/// first of all whose signatures it can check.
///
/// A Merkle Tree Certificate (draft-ietf-plants-merkle-tree-certs) in the
/// set goes, wherever it stands, to the clients that say they can check it:
/// over TLS 1.3, naming its authority in the extension `trust_anchors`, as
/// Chrome does. Everyone else gets an ordinary certificate, so add one for
/// the same name. What the authority puts beside it in the PEM file
/// (`CERTIFICATE PROPERTIES`) is followed. The kind without signatures, for
/// clients that know a landmark of its log, is not chosen while there is
/// another certificate for the name.
///
/// [`replace_pem`](Self::replace_pem) swaps the whole set at once, for a
/// renewed certificate: handshakes that start afterwards get the new set,
/// connections already open keep theirs. A client that resumes an earlier
/// session is not shown a certificate again, as TLS allows: session tickets
/// stay valid across a replacement.
///
/// ```no_run
/// use giong_tls::{Certificates, TlsAcceptor};
///
/// # fn main() -> std::io::Result<()> {
/// let certs = Certificates::from_pem(&std::fs::read("api.pem")?, &std::fs::read("api.key")?)?;
/// certs.add_pem(&std::fs::read("www.pem")?, &std::fs::read("www.key")?)?;
/// let acceptor = TlsAcceptor::with_certificates(&certs)?;
///
/// // Later, when the certificates have been renewed:
/// certs.replace_pem(&[
///     (&std::fs::read("api.pem")?, &std::fs::read("api.key")?),
///     (&std::fs::read("www.pem")?, &std::fs::read("www.key")?),
/// ])?;
/// # let _ = acceptor;
/// # Ok(())
/// # }
/// ```
///
/// The set of an ACME client (`giong_http::acme::Renewer::certificates`) is
/// the one that can be empty: until the first certificate is issued, clients
/// are refused with `GIONG-E2044`.
#[derive(Clone)]
pub struct Certificates {
    set: Arc<RwLock<Arc<[Entry]>>>,
    /// Answers the authority's checks of a set an ACME client keeps.
    answer: Option<Answer>,
}

impl Certificates {
    /// One certificate chain and its private key, both in PEM form, the
    /// server's own certificate first.
    pub fn from_pem(cert_chain: &[u8], private_key: &[u8]) -> io::Result<Self> {
        let key = certified(cert_chain, private_key)?;
        Ok(Self {
            set: Arc::new(RwLock::new(Arc::from(vec![key]))),
            answer: None,
        })
    }

    /// Adds another chain and its key, presented to clients that ask for a
    /// name it is valid for. Every clone, and every acceptor made from one,
    /// sees it from the next handshake on.
    pub fn add_pem(&self, cert_chain: &[u8], private_key: &[u8]) -> io::Result<()> {
        let key = certified(cert_chain, private_key)?;
        let mut set = self.set.write().unwrap_or_else(|e| e.into_inner());
        let mut keys = set.to_vec();
        keys.push(key);
        *set = Arc::from(keys);
        Ok(())
    }

    /// Replaces the whole set with `chains`, each a certificate chain and its
    /// private key in PEM form, in the order of preference. Every chain is
    /// checked first: on an error nothing changes.
    pub fn replace_pem(&self, chains: &[(&[u8], &[u8])]) -> io::Result<()> {
        if chains.is_empty() {
            return Err(bad_certificate_data(
                "replace_pem was given no certificate; a server needs at least one",
            ));
        }
        let keys = chains
            .iter()
            .map(|(chain, key)| certified(chain, key))
            .collect::<io::Result<Vec<_>>>()?;
        *self.set.write().unwrap_or_else(|e| e.into_inner()) = Arc::from(keys);
        Ok(())
    }

    /// One certificate chain in PEM form, the server's own certificate
    /// first, whose private key stays in a separate process: the server never
    /// reads the key.
    ///
    /// A small child process (the *key process*, `giong-tls-key-process`
    /// in `ps`) reads `key_file`, checks the key, locks itself down with a
    /// seccomp filter and from then on only signs handshakes for the server.
    /// A bug that lets an attacker read the server's memory, or run code in
    /// it, cannot take the key away; at most it can ask for signatures while
    /// it lasts. Only full handshakes sign: resumed ones cost nothing more.
    ///
    /// The child is this program started again (`/proc/self/exe`), so make
    /// the certificates before a sandbox that forbids running programs. The
    /// server's user can still read `key_file` from disk: deny it to the
    /// server after start-up (a Landlock or container policy, or a key file
    /// readable only by a user the server then stops being) to keep the key
    /// out of reach entirely. The key process exits when the last
    /// certificate set using it is dropped, and with the server.
    ///
    /// Linux only for now; elsewhere it fails with
    /// [`KeyProcessStart`](giong::error::Code::KeyProcessStart), as it does
    /// when the key cannot be read or does not belong to the certificate.
    ///
    /// ```no_run
    /// use giong_tls::{Certificates, TlsAcceptor};
    ///
    /// # fn main() -> std::io::Result<()> {
    /// let certs = Certificates::from_pem_isolated(&std::fs::read("api.pem")?, "/etc/api/key.pem")?;
    /// let acceptor = TlsAcceptor::with_certificates(&certs)?;
    /// # let _ = acceptor;
    /// # Ok(())
    /// # }
    /// ```
    pub fn from_pem_isolated(cert_chain: &[u8], key_file: impl AsRef<Path>) -> io::Result<Self> {
        let key = certified_isolated(cert_chain, key_file.as_ref())?;
        Ok(Self {
            set: Arc::new(RwLock::new(Arc::from(vec![key]))),
            answer: None,
        })
    }

    /// Adds another chain whose private key stays in a key process of its
    /// own, as with [`from_pem_isolated`](Self::from_pem_isolated).
    pub fn add_pem_isolated(
        &self,
        cert_chain: &[u8],
        key_file: impl AsRef<Path>,
    ) -> io::Result<()> {
        let key = certified_isolated(cert_chain, key_file.as_ref())?;
        let mut set = self.set.write().unwrap_or_else(|e| e.into_inner());
        let mut keys = set.to_vec();
        keys.push(key);
        *set = Arc::from(keys);
        Ok(())
    }

    /// Replaces the whole set with `chains`, each a certificate chain in PEM
    /// form and the path of its private key file, read by a new key process
    /// of its own, as with [`from_pem_isolated`](Self::from_pem_isolated).
    /// Every chain is checked and every key process started first: on an
    /// error nothing changes. The old key processes exit once the
    /// handshakes still using them are done.
    pub fn replace_pem_isolated(&self, chains: &[(&[u8], &Path)]) -> io::Result<()> {
        if chains.is_empty() {
            return Err(bad_certificate_data(
                "replace_pem_isolated was given no certificate; a server needs at least one",
            ));
        }
        let keys = chains
            .iter()
            .map(|(chain, key_file)| certified_isolated(chain, key_file))
            .collect::<io::Result<Vec<_>>>()?;
        *self.set.write().unwrap_or_else(|e| e.into_inner()) = Arc::from(keys);
        Ok(())
    }

    /// How many chains the set holds.
    pub fn len(&self) -> usize {
        self.current().len()
    }

    /// `true` only for the set of an ACME client that has no certificate
    /// yet: every other set holds at least one chain.
    pub fn is_empty(&self) -> bool {
        self.current().is_empty()
    }

    /// An empty set whose handshakes ask `answer` about the authority's
    /// checks (see [`crate::acme`]).
    pub(crate) fn answering(answer: Answer) -> Self {
        Self {
            set: Arc::new(RwLock::new(Arc::from(Vec::new()))),
            answer: Some(answer),
        }
    }

    /// `true` for the set of an ACME client.
    pub(crate) fn answers(&self) -> bool {
        self.answer.is_some()
    }

    /// The hash that answers a check of `name`.
    pub(crate) fn answer(&self, name: &str) -> Option<[u8; 32]> {
        self.answer.as_ref().and_then(|answer| answer(name))
    }

    fn current(&self) -> Arc<[Entry]> {
        self.set.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn resolver(&self) -> Arc<dyn ResolvesServerCert> {
        Arc::new(Resolver {
            certificates: self.clone(),
            requested: None,
        })
    }

    /// The resolver for a client whose ClientHello starts with `hello`, if
    /// it names the authority of a Merkle Tree Certificate in the set.
    pub(crate) fn resolver_for(&self, hello: &[u8]) -> Option<Arc<dyn ResolvesServerCert>> {
        let set = self.current();
        if set.len() < 2 || set.iter().all(|entry| entry.merkle_tree.is_none()) {
            return None;
        }
        let requested = trust_anchors::requested(hello)?;
        let named = |entry: &Entry| {
            let anchors = entry.merkle_tree.as_ref();
            anchors.is_some_and(|anchors| anchors.named_in(&requested))
        };
        if !set.iter().any(named) {
            return None;
        }
        Some(Arc::new(Resolver {
            certificates: self.clone(),
            requested: Some(requested),
        }))
    }
}

impl fmt::Debug for Certificates {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Certificates")
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

/// One chain of a set.
#[derive(Clone)]
struct Entry {
    key: Arc<CertifiedKey>,
    /// What a client names to get it, if it is a Merkle Tree Certificate.
    merkle_tree: Option<Anchors>,
}

impl Entry {
    fn new(key: CertifiedKey, cert_chain: &[u8]) -> io::Result<Self> {
        let merkle_tree = match key.cert.first() {
            Some(der) => Anchors::of(der, cert_chain)?,
            None => None,
        };
        Ok(Self {
            key: Arc::new(key),
            merkle_tree,
        })
    }

    fn is_valid_for(&self, name: &ServerName<'_>) -> bool {
        self.key
            .end_entity_cert()
            .ok()
            .and_then(|der| webpki::EndEntityCert::try_from(der).ok())
            .is_some_and(|cert| cert.verify_is_valid_for_subject_name(name).is_ok())
    }
}

fn certified(cert_chain: &[u8], private_key: &[u8]) -> io::Result<Entry> {
    use rustls::pki_types::pem::PemObject;
    let certs: Vec<CertificateDer<'static>> = pem_certs(cert_chain)?;
    let key = PrivateKeyDer::from_pem_slice(private_key).map_err(bad_key)?;
    let key = CertifiedKey::from_der(certs, key, &provider()).map_err(mismatched_key)?;
    Entry::new(key, cert_chain)
}

fn certified_isolated(cert_chain: &[u8], key_file: &Path) -> io::Result<Entry> {
    let certs: Vec<CertificateDer<'static>> = pem_certs(cert_chain)?;
    // The key process reads the file, outside the capability grants in
    // force here: under one it gets the file open, and reads no other.
    let open = giong::companion::granted_file(key_file)?;
    let key = CertifiedKey::new(certs, crate::key_process::spawn(key_file, open)?);
    match key.keys_match() {
        Ok(()) | Err(rustls::Error::InconsistentKeys(rustls::InconsistentKeys::Unknown)) => {
            Entry::new(key, cert_chain)
        }
        Err(e) => Err(mismatched_key(e)),
    }
}

/// Picks the certificate for a ClientHello.
struct Resolver {
    certificates: Certificates,
    /// The trust anchors the client named, where that matters.
    requested: Option<Requested>,
}

impl fmt::Debug for Resolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Resolver")
    }
}

impl ResolvesServerCert for Resolver {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let set = self.certificates.current();
        if set.len() < 2 {
            return set.first().map(|entry| entry.key.clone());
        }
        let (schemes, requested) = (hello.signature_schemes(), self.requested.as_ref());
        let name = hello.server_name().and_then(|n| n.try_into().ok());
        name.and_then(|name| best(&set, Some(&name), schemes, requested))
            .or_else(|| best(&set, None, schemes, requested))
            .map(|entry| entry.key.clone())
    }
}

/// How well a chain suits a client, the best last.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Fit {
    /// A Merkle Tree Certificate the client did not name the authority of.
    Unnamed,
    /// The client cannot check its key's signatures.
    OtherKey,
    Suits,
    /// A Merkle Tree Certificate the client can check.
    Named,
}

/// The chain of `set` that suits the client best among those valid for
/// `name`, or among all of them without one; the first of equals.
fn best<'a>(
    set: &'a [Entry],
    name: Option<&ServerName<'_>>,
    schemes: &[SignatureScheme],
    requested: Option<&Requested>,
) -> Option<&'a Entry> {
    let most = match requested {
        Some(_) => Fit::Named,
        None => Fit::Suits,
    };
    let mut best: Option<(Fit, &Entry)> = None;
    for entry in set {
        // What costs nothing to tell comes first: a set may be long.
        let hoped = match &entry.merkle_tree {
            None => Fit::Suits,
            Some(anchors) if requested.is_some_and(|r| anchors.named_in(r)) => Fit::Named,
            Some(_) => Fit::Unnamed,
        };
        let beaten = |fit: Fit| best.is_some_and(|(so_far, _)| so_far >= fit);
        if beaten(hoped) || !name.map_or(true, |name| entry.is_valid_for(name)) {
            continue;
        }
        let signs = || entry.key.key.choose_scheme(schemes).is_some();
        let fit = match hoped {
            Fit::Suits if !signs() => Fit::OtherKey,
            Fit::Named if !signs() => Fit::Unnamed,
            fit => fit,
        };
        if !beaten(fit) {
            best = Some((fit, entry));
        }
        if fit == most {
            break;
        }
    }
    best.map(|(_, entry)| entry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::self_signed::{sequence, tlv, INTEGER, OCTET_STRING};
    use crate::trust_anchors::tests::{certificate, naming};
    use crate::TlsAcceptor;

    fn pair(names: &[&str]) -> (String, String) {
        let key = rcgen::KeyPair::generate().unwrap();
        let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        let cert = rcgen::CertificateParams::new(names)
            .unwrap()
            .self_signed(&key)
            .unwrap();
        (cert.pem(), key.serialize_pem())
    }

    fn chosen(certs: &Certificates, name: &str) -> Vec<u8> {
        let acceptor = TlsAcceptor::with_certificates(certs).unwrap();
        presented(&acceptor, &hello(name, |_| true))
    }

    /// The ClientHello of a client that asks for `name` and can check the
    /// signatures `wanted` names.
    fn hello(name: &str, wanted: fn(SignatureScheme) -> bool) -> Vec<u8> {
        let mut provider = crate::base_provider();
        let schemes = provider.signature_verification_algorithms.mapping;
        let kept = schemes
            .iter()
            .copied()
            .filter(|(scheme, _)| wanted(*scheme));
        provider.signature_verification_algorithms.mapping = kept.collect::<Vec<_>>().leak();
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        let name = ServerName::try_from(name.to_string()).unwrap();
        let mut client = rustls::ClientConnection::new(Arc::new(config), name).unwrap();
        let mut hello = Vec::new();
        client.write_tls(&mut hello).unwrap();
        hello
    }

    /// The certificate `acceptor` answers a ClientHello with.
    fn presented(acceptor: &TlsAcceptor, hello: &[u8]) -> Vec<u8> {
        let mut read = rustls::server::Acceptor::default();
        read.read_tls(&mut &hello[..]).unwrap();
        let accepted = read.accept().ok().flatten().expect("a ClientHello");
        let config = acceptor.config_for(hello);
        let key = config.cert_resolver.resolve(accepted.client_hello());
        key.unwrap().end_entity_cert().unwrap().to_vec()
    }

    fn der(pem: &str) -> Vec<u8> {
        pem_certs(pem.as_bytes()).unwrap()[0].to_vec()
    }

    #[test]
    fn the_name_picks_the_certificate_and_the_first_is_the_fallback() {
        let (api, api_key) = pair(&["api.example.com"]);
        let (www, www_key) = pair(&["www.example.com", "example.com"]);
        let (wild, wild_key) = pair(&["*.internal.example.com"]);
        let certs = Certificates::from_pem(api.as_bytes(), api_key.as_bytes()).unwrap();
        certs.add_pem(www.as_bytes(), www_key.as_bytes()).unwrap();
        certs.add_pem(wild.as_bytes(), wild_key.as_bytes()).unwrap();
        assert_eq!(certs.len(), 3);
        assert_eq!(chosen(&certs, "api.example.com"), der(&api));
        assert_eq!(chosen(&certs, "example.com"), der(&www));
        assert_eq!(chosen(&certs, "db.internal.example.com"), der(&wild));
        assert_eq!(chosen(&certs, "other.org"), der(&api));
    }

    #[test]
    fn replace_is_all_or_nothing() {
        let (a, a_key) = pair(&["a.example.com"]);
        let (b, b_key) = pair(&["b.example.com"]);
        let certs = Certificates::from_pem(a.as_bytes(), a_key.as_bytes()).unwrap();
        let clone = certs.clone();
        // A key that does not belong to its certificate: nothing changes.
        let err = certs
            .replace_pem(&[
                (b.as_bytes(), b_key.as_bytes()),
                (b.as_bytes(), a_key.as_bytes()),
            ])
            .unwrap_err();
        assert_eq!(
            giong::error::code(&err),
            Some(giong::error::Code::BadCertificateData),
            "{err}"
        );
        assert_eq!(chosen(&clone, "b.example.com"), der(&a));
        assert!(certs.replace_pem(&[]).is_err());
        certs
            .replace_pem(&[(b.as_bytes(), b_key.as_bytes())])
            .unwrap();
        assert_eq!(clone.len(), 1);
        assert_eq!(chosen(&clone, "a.example.com"), der(&b));
    }

    fn key_of(algorithm: &'static rcgen::SignatureAlgorithm, name: &str) -> (String, String) {
        let key = rcgen::KeyPair::generate_for(algorithm).unwrap();
        let params = rcgen::CertificateParams::new(vec![name.to_string()]).unwrap();
        let cert = params.self_signed(&key).unwrap();
        (cert.pem(), key.serialize_pem())
    }

    /// The set of `chains`, in that order.
    fn set(chains: &[&(String, String)]) -> TlsAcceptor {
        let pem = |i: usize| (chains[i].0.as_bytes(), chains[i].1.as_bytes());
        let certs = Certificates::from_pem(pem(0).0, pem(0).1).unwrap();
        for i in 1..chains.len() {
            certs.add_pem(pem(i).0, pem(i).1).unwrap();
        }
        TlsAcceptor::with_certificates(&certs).unwrap()
    }

    #[test]
    fn of_two_keys_for_a_name_the_client_gets_one_it_can_check() {
        let ed = key_of(&rcgen::PKCS_ED25519, "api.example.com");
        let p256 = key_of(&rcgen::PKCS_ECDSA_P256_SHA256, "api.example.com");
        let other = key_of(&rcgen::PKCS_ED25519, "www.example.com");
        let all = hello("api.example.com", |_| true);
        let no_ed = hello("api.example.com", |s| s != SignatureScheme::ED25519);
        let only_ed = hello("api.example.com", |s| s == SignatureScheme::ED25519);
        for (acceptor, first) in [
            (set(&[&other, &ed, &p256]), &ed),
            (set(&[&other, &p256, &ed]), &p256),
        ] {
            assert_eq!(presented(&acceptor, &all), der(&first.0));
            assert_eq!(presented(&acceptor, &no_ed), der(&p256.0));
            assert_eq!(presented(&acceptor, &only_ed), der(&ed.0));
            // No name matches: the first one the client can check.
            let stranger = hello("db.example.com", |s| s != SignatureScheme::ED25519);
            assert_eq!(presented(&acceptor, &stranger), der(&p256.0));
        }
        // Nothing suits: the name decides, and the handshake fails.
        let acceptor = set(&[&other, &ed]);
        assert_eq!(presented(&acceptor, &no_ed), der(&ed.0));
    }

    /// A Merkle Tree Certificate for `name` from the authority 44947.3.1.
    fn merkle_tree(name: &str, signatures: usize) -> (String, String) {
        // An ML-DSA-44 key from its seed (RFC 9881).
        let id = [0x06, 0x09, 0x60, 0x86, 0x48, 1, 0x65, 3, 4, 3, 0x11];
        let private = tlv(OCTET_STRING, &tlv(0x80, &[7; 32]));
        let key = sequence(&[&tlv(INTEGER, &[0]), &sequence(&[&id]), &private]);
        let loaded = provider()
            .key_provider
            .load_private_key(PrivateKeyDer::Pkcs8(key.clone().into()))
            .unwrap();
        let spki = loaded.public_key().unwrap();
        let der = certificate("44947.3.1", name, &spki, signatures);
        let pem = |label, der: &[u8]| crate::self_signed::pem(label, der);
        (pem("CERTIFICATE", &der), pem("PRIVATE KEY", &key))
    }

    #[test]
    fn a_merkle_tree_certificate_goes_to_clients_that_name_its_authority() {
        let tree = merkle_tree("api.example.com", 2);
        let p384 = key_of(&rcgen::PKCS_ECDSA_P384_SHA384, "api.example.com");
        // OpenSSL, Go and Node: ML-DSA, and no trust anchors.
        let plain = hello("api.example.com", |_| true);
        let chrome = naming(&plain, &["44947.2.1", "44947.3.1", "11129.9.1"]);
        let others = naming(&plain, &["44947.2.1", "11129.9.1"]);
        let no_mldsa = hello("api.example.com", |s| s != SignatureScheme::ML_DSA_44);
        let no_mldsa = naming(&no_mldsa, &["44947.3.1"]);
        for acceptor in [set(&[&tree, &p384]), set(&[&p384, &tree])] {
            assert_eq!(presented(&acceptor, &plain), der(&p384.0));
            assert_eq!(presented(&acceptor, &chrome), der(&tree.0));
            assert_eq!(presented(&acceptor, &others), der(&p384.0));
            assert_eq!(presented(&acceptor, &no_mldsa), der(&p384.0));
            let stranger = naming(&hello("www.example.com", |_| true), &["44947.3.1"]);
            assert_eq!(presented(&acceptor, &stranger), der(&tree.0));
            // What the acceptor is set to stays as it was.
            let acceptor = acceptor.alpn(&[b"h2"]);
            let config = acceptor.config_for(&chrome);
            assert_eq!(config.alpn_protocols, [b"h2"]);
            let sessions = &acceptor.config.session_storage;
            assert!(Arc::ptr_eq(sessions, &config.session_storage));
        }
        // The name comes first.
        let www = merkle_tree("www.example.com", 2);
        assert_eq!(presented(&set(&[&www, &p384]), &chrome), der(&p384.0));
        // One for landmarks is not sent while there is another.
        let landmark = merkle_tree("api.example.com", 0);
        assert_eq!(presented(&set(&[&landmark, &p384]), &chrome), der(&p384.0));
        // Alone it goes to everyone, as any certificate does.
        for hello in [&plain, &chrome] {
            assert_eq!(presented(&set(&[&tree]), hello), der(&tree.0));
        }
    }
}
