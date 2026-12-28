//! The server's certificates: one or several, chosen by the name the client
//! asks for (SNI), and replaceable while the server runs.

use std::fmt;
use std::io;
use std::path::Path;
use std::sync::{Arc, RwLock};

use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;

use crate::acme::Answer;
use crate::{bad_certificate_data, bad_key, mismatched_key, pem_certs, provider};

/// The certificates a [`TlsAcceptor`](crate::TlsAcceptor) presents: one
/// chain or several, and replaceable while the server runs.
///
/// Cheap to clone; clones share the same set. With several, each handshake
/// gets the first one valid for the name the client asked for through SNI,
/// and the first one of all when the client sent no name or none matches.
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
    set: Arc<RwLock<Arc<[Arc<CertifiedKey>]>>>,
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

    fn current(&self) -> Arc<[Arc<CertifiedKey>]> {
        self.set.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn resolver(&self) -> Arc<dyn ResolvesServerCert> {
        Arc::new(Resolver(self.clone()))
    }
}

impl fmt::Debug for Certificates {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Certificates")
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

fn certified(cert_chain: &[u8], private_key: &[u8]) -> io::Result<Arc<CertifiedKey>> {
    use rustls::pki_types::pem::PemObject;
    let certs: Vec<CertificateDer<'static>> = pem_certs(cert_chain)?;
    let key = PrivateKeyDer::from_pem_slice(private_key).map_err(bad_key)?;
    let key = CertifiedKey::from_der(certs, key, &provider()).map_err(mismatched_key)?;
    Ok(Arc::new(key))
}

fn certified_isolated(cert_chain: &[u8], key_file: &Path) -> io::Result<Arc<CertifiedKey>> {
    let certs: Vec<CertificateDer<'static>> = pem_certs(cert_chain)?;
    // The key process reads the file, outside the capability grants in
    // force here: under one it gets the file open, and reads no other.
    let open = giong::companion::granted_file(key_file)?;
    let key = CertifiedKey::new(certs, crate::key_process::spawn(key_file, open)?);
    match key.keys_match() {
        Ok(()) | Err(rustls::Error::InconsistentKeys(rustls::InconsistentKeys::Unknown)) => {
            Ok(Arc::new(key))
        }
        Err(e) => Err(mismatched_key(e)),
    }
}

/// Picks the certificate for a ClientHello.
struct Resolver(Certificates);

impl fmt::Debug for Resolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Resolver")
    }
}

impl ResolvesServerCert for Resolver {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let set = self.0.current();
        if set.len() > 1 {
            if let Some(name) = hello.server_name() {
                if let Some(key) = for_name(&set, name) {
                    return Some(key);
                }
            }
        }
        set.first().cloned()
    }
}

/// The first certificate of `set` valid for the DNS name `name`.
fn for_name(set: &[Arc<CertifiedKey>], name: &str) -> Option<Arc<CertifiedKey>> {
    let name = rustls::pki_types::ServerName::try_from(name).ok()?;
    set.iter()
        .find(|key| {
            key.end_entity_cert()
                .ok()
                .and_then(|der| webpki::EndEntityCert::try_from(der).ok())
                .is_some_and(|cert| cert.verify_is_valid_for_subject_name(&name).is_ok())
        })
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let set = certs.current();
        for_name(&set, name)
            .or_else(|| set.first().cloned())
            .unwrap()
            .end_entity_cert()
            .unwrap()
            .to_vec()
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
}
