//! What of `giong::grant` is in every build: a library asks before an effect
//! of its own, whether or not the program has grants. What the grants say is
//! in tests/grant.rs.

use std::error::Error;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use giong::grant::{check, is_refusal, Effect};

/// Each way to say what an effect is, with the kinds of path a library has.
/// Under no grant, and without the feature, all is allowed.
#[test]
fn a_library_asks_in_every_build() {
    let (owned, addr) = (PathBuf::from("/tmp/x"), "192.0.2.1:80".parse().unwrap());
    let command = Command::new("sh");
    let ask = move || {
        for effect in [
            Effect::connect(addr),
            Effect::connect_unix("/tmp/x.sock"),
            Effect::listen(addr),
            Effect::read(&owned),
            Effect::read(&String::from("relative")),
            Effect::read(Path::new("/tmp/x")),
            Effect::write(owned.as_os_str()),
            Effect::run(&command),
        ] {
            assert!(!format!("{effect:?}").is_empty());
            check(effect).unwrap();
        }
    };
    ask();
    giong::block_on(async move { ask() });
}

/// Whether an effect can go to another thread is part of its type, the same
/// with the feature and without.
#[test]
fn an_effect_can_be_sent() {
    fn ok<T: Send + Sync + Unpin>() {}
    ok::<Effect<'static>>();
}

/// An error of another crate, which passes on its source.
#[derive(Debug)]
struct Theirs<E>(E);

impl<E> fmt::Display for Theirs<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("theirs")
    }
}

impl<E: Error + 'static> Error for Theirs<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.0)
    }
}

/// `e` in each kind of wrapper there is.
fn wrapped(e: impl Fn() -> io::Error) -> Vec<Box<dyn Error>> {
    use giong::error::{Code, Error};
    let deep = (0..10).fold(e(), |e, _| io::Error::other(Theirs(e)));
    vec![
        Box::new(e()),
        Box::new(Theirs(e())),
        Box::new(io::Error::other(e())),
        Box::new(io::Error::other(Theirs(e()))),
        Box::new(Arc::new(e())),
        Box::new(Box::new(e())),
        Box::new(Theirs(Arc::new(e()))),
        Box::new(io::Error::other(Arc::new(e()))),
        Box::new(Error::wrap(Code::HttpServerOverloaded, Theirs(e()))),
        Box::new(Error::new(Code::HostNotFound, "what", "fix").with_source(e())),
        Box::new(deep),
    ]
}

/// The system refuses too, and a program may well try that again.
#[test]
fn what_the_system_refuses_is_no_refusal() {
    for e in wrapped(|| io::ErrorKind::PermissionDenied.into()) {
        assert!(!is_refusal(&*e), "{e:?}");
    }
    for e in wrapped(|| io::Error::from_raw_os_error(13)) {
        assert!(!is_refusal(&*e), "{e:?}");
    }
}

#[cfg(feature = "grants")]
mod under_a_grant {
    use super::*;
    use giong::error::{code, Code};
    use giong::grant::Grant;

    /// What `work` fails with under a grant of nothing.
    fn refused<T>(work: impl std::future::Future<Output = io::Result<T>>) -> io::Error {
        let nothing = Grant::builder("nothing").build().unwrap();
        let result = giong::block_on(nothing.scope(|| work));
        result.err().expect("the grant allows nothing")
    }

    #[test]
    fn a_refusal_is_found_through_everything_that_has_a_source() {
        let asked = || refused(async { check(Effect::connect(([192, 0, 2, 1], 80).into())) });
        let opened = || refused(giong::fs::read("/etc/hostname"));
        #[cfg(feature = "unstable-grants")]
        let secret = || refused(async { giong::grant::secret("TOKEN") });
        for (e, wanted) in [
            (&asked as &dyn Fn() -> io::Error, Code::GrantDenied),
            (&opened, Code::GrantDenied),
            #[cfg(feature = "unstable-grants")]
            (&secret, Code::SecretDenied),
        ] {
            assert_eq!(code(&e()), Some(wanted));
            assert_eq!(e().kind(), io::ErrorKind::PermissionDenied);
            for e in wrapped(e) {
                assert!(is_refusal(&*e), "{e:?}");
            }
        }
        // The message is the refusal's own, and its cause says it again for
        // a report that shows the causes alone.
        let e = asked();
        assert!(e.to_string().contains(r#"grant "nothing" refused"#), "{e}");
        let cause = e.source().unwrap().to_string();
        assert_eq!(cause, "a capability grant refused it");
    }

    /// What an effect names is often what somebody sent. It adds no line to a
    /// log, moves nothing on a terminal, and does not fill either.
    #[test]
    fn a_message_is_one_line_whatever_somebody_sent() {
        let long = "x/".repeat(50_000);
        for (sent, seen) in [
            ("a\nb", "a\\nb"),
            ("a\r\u{1b}[2Jb", "a\\r\\u{1b}[2Jb"),
            ("a\u{202e}\u{85}b", "a\\u{202e}\\u{85}b"),
            (&*long, "... ("),
        ] {
            let host = format!("{sent}.example.com");
            let path = format!("/srv/{sent}");
            let command = Command::new(&path);
            let allowed = Grant::builder("nothing").connect("*.example.com:443");
            let errors = [
                refused(giong::fs::read(&path)),
                refused(async { check(Effect::read(&path)) }),
                refused(async { check(Effect::write(&format!("{path}/.."))) }),
                refused(async { check(Effect::connect_unix(&path)) }),
                refused(async { check(Effect::run(&command)) }),
                refused(giong::net::TcpStream::connect((&*host, 443))),
                refused(giong::net::lookup_host((&*host, 443))),
                #[cfg(feature = "unstable-grants")]
                refused(async { giong::grant::secret(sent) }),
                // One that a rule matches, and that leads somewhere else.
                giong::block_on(allowed.build().unwrap().scope(|| async {
                    let to = vec!["10.0.0.1:443".parse().unwrap()];
                    giong::companion::check_leads(&host, 443, to).unwrap_err()
                })),
            ];
            for e in errors {
                assert!(is_refusal(&e), "{e}");
                let said = e.to_string();
                assert!(said.contains(seen), "{seen:?} in {said}");
                assert!(!said.contains(sent), "{said:?}");
                assert!(!said.contains(['\n', '\r', '\u{1b}', '\u{85}', '\u{202e}']));
                assert!(said.len() < 4096, "{}: {said}", said.len());
            }
        }
    }

    /// The code alone, which anybody can write into an error, is none.
    #[test]
    fn only_a_grant_refuses() {
        let made_up = giong::error::Error::new(Code::GrantDenied, "what", "fix");
        assert!(!is_refusal(&io::Error::from(made_up)));
    }

    /// The variables that a command sets are part of what is asked: they can
    /// make a program run another. Its directory is not, as its path is whole.
    #[test]
    fn a_command_is_judged_as_it_is_set_up() {
        let program = std::env::current_exe().unwrap();
        let grant = Grant::builder("one").run(&program).build().unwrap();
        let command = || Command::new(&program);
        let own = std::env::var_os("PATH").unwrap();
        let work = async {
            check(Effect::run(&command()))?;
            check(Effect::run(command().env("PATH", &own)))?;
            check(Effect::run(command().env_remove("PATH")))?;
            check(Effect::run(command().env_clear()))?;
            check(Effect::run(command().env_clear().env("PATH", &own)))?;
            check(Effect::run(command().current_dir("/").arg("--help")))?;
            // One that the process has with another value, and one that it has
            // not.
            for (name, value) in [("PATH", "/planted"), ("LD_PRELOAD", "/planted.so")] {
                let e = check(Effect::run(command().env(name, value))).unwrap_err();
                assert!(is_refusal(&e));
                assert!(e.to_string().contains(&format!("sets `{name}`")), "{e}");
            }
            // The same program by a path with another spelling.
            let other = program.parent().unwrap().join(".").join("x").join("..");
            let other = other.join(program.file_name().unwrap());
            for other in [&other, Path::new("sh")] {
                let e = check(Effect::run(&Command::new(other))).unwrap_err();
                assert!(is_refusal(&e), "{e}");
            }
            Ok::<_, io::Error>(())
        };
        giong::block_on(grant.scope(|| work)).unwrap();
    }
}
