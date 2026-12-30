//! Capability grants (`grants`): each effect allowed and refused,
//! narrowing, names that lead to loopback, symbolic links out of a granted
//! directory, secrets, audit mode, the journal. How work comes under a grant
//! is in tests/grant_scope.rs, and that none gets rid of it in
//! tests/grant_escape.rs.
#![cfg(feature = "grants")]

use std::io;
use std::net::SocketAddr;
#[cfg(unix)]
use std::path::PathBuf;

use giong::companion::{check_name, check_open, KnownAddr};
use giong::error::{self, Code};
use giong::grant::{self, Access, Effect, Grant, GrantScope};
#[cfg(feature = "unstable-grants")]
use giong::grant::{Secret, Verdict};
use giong::net::{Resolver, ResolverConfig, TcpListener, TcpStream, UdpSocket};

fn code(e: &io::Error) -> Option<Code> {
    error::code(e)
}

/// `work` under `grant`: the one place where the tests here enter a grant.
fn under<T, F>(grant: Grant, work: impl FnOnce() -> F) -> GrantScope<F>
where
    F: std::future::Future<Output = io::Result<T>>,
{
    grant.scope(work)
}

fn expect_denied<T: std::fmt::Debug>(r: io::Result<T>, code_wanted: Code) -> io::Error {
    let e = r.expect_err("the grant should have refused this");
    assert_eq!(code(&e), Some(code_wanted), "{e}");
    assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
    e
}

/// Whether the grants in force allow starting the program `name`.
fn check_program(name: &str) -> io::Result<()> {
    grant::check(Effect::run(&std::process::Command::new(name)))
}

/// Taken by the tests that read the journal: `grant::decisions` empties
/// it, so two such tests at once would take each other's decisions.
#[cfg(feature = "unstable-grants")]
static JOURNAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A listener on loopback and its port.
fn listener() -> (TcpListener, u16) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    (l, port)
}

/// A fresh directory under the system's temporary directory.
#[cfg(unix)]
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("giong-grant-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(dir).unwrap()
}

#[test]
fn connect_by_name_and_by_address() {
    giong::block_on(async {
        let (l, port) = listener();
        let accept = giong::spawn(async move {
            for _ in 0..2 {
                drop(l.accept().await.unwrap());
            }
        });
        let by_name = Grant::builder("by-name")
            .connect(&format!("localhost:{port}"))
            .build()
            .unwrap();
        under(by_name.clone(), || async {
            TcpStream::connect(("localhost", port)).await?;
            // Another port of the same host is not granted.
            let other = TcpStream::connect(("localhost", port.wrapping_add(1))).await;
            expect_denied(other, Code::GrantDenied);
            // An address no rule names, and that no granted name
            // resolved to for this port.
            let e = expect_denied(
                TcpStream::connect("10.255.255.1:80").await,
                Code::GrantDenied,
            );
            assert!(e.to_string().contains("by-name"), "{e}");
            Ok(())
        })
        .await
        .unwrap();
        let by_net = Grant::builder("by-net")
            .connect(&format!("127.0.0.1:{port}"))
            .build()
            .unwrap();
        under(by_net, || async {
            TcpStream::connect(("127.0.0.1", port)).await?;
            expect_denied(
                TcpStream::connect(("localhost", port)).await,
                Code::GrantDenied,
            );
            Ok(())
        })
        .await
        .unwrap();
        accept.await.unwrap();
    });
}

#[test]
fn nothing_is_checked_without_a_grant() {
    giong::block_on(async {
        let (l, port) = listener();
        let accept = giong::spawn(async move { drop(l.accept().await.unwrap()) });
        assert!(!giong::companion::active());
        TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        accept.await.unwrap();
    });
}

#[test]
fn a_granted_name_cannot_rebind_to_loopback() {
    giong::block_on(async {
        // Names under .localhost resolve to loopback (RFC 6761), as a
        // rebound name would.
        let g = Grant::builder("rebind")
            .connect("app.localhost:*")
            .build()
            .unwrap();
        under(g, || async {
            let e = expect_denied(
                giong::net::lookup_host("app.localhost:80").await,
                Code::GrantDenied,
            );
            assert!(e.to_string().contains("a loopback address"), "{e}");
            expect_denied(
                TcpStream::connect("app.localhost:80").await,
                Code::GrantDenied,
            );
            Ok(())
        })
        .await
        .unwrap();
    });
}

/// An address rule for one port does not open the others of that address to
/// a granted name that leads there.
#[test]
fn a_rule_for_a_port_opens_no_other_to_a_rebound_name() {
    giong::block_on(async {
        let (_a, a) = listener();
        let (_b, b) = listener();
        let g = Grant::builder("one port")
            .connect("app.localhost:*")
            .connect(&format!("127.0.0.1:{a}"))
            .build()
            .unwrap();
        let work = async {
            let name = "app.localhost";
            TcpStream::connect((name, a)).await?;
            let e = expect_denied(TcpStream::connect((name, b)).await, Code::GrantDenied);
            // Of ::1 and 127.0.0.1, whichever comes first.
            let rules = [
                format!("`connect [::1]:{b}`"),
                format!("`connect 127.0.0.1:{b}`"),
            ];
            assert!(rules.iter().any(|r| e.to_string().contains(r)), "{e}");
            // The rule is shown with its port.
            let e = expect_denied(
                TcpStream::connect(("127.0.0.1", b)).await,
                Code::GrantDenied,
            );
            let rule = format!("app.localhost:*, 127.0.0.1:{a}");
            assert!(e.to_string().contains(&rule), "{e}");

            giong::net::lookup_host((name, a)).await?;
            expect_denied(giong::net::lookup_host((name, b)).await, Code::GrantDenied);
            // A connection that is open already, as giong-http's client
            // keeps them.
            let to = |port| std::net::SocketAddr::from(([127, 0, 0, 1], port));
            check_open(name, a, || Ok(to(a)))?;
            expect_denied(check_open(name, b, || Ok(to(b))), Code::GrantDenied);
            // Without a port the name is answered; connecting to the
            // address then counts for itself.
            let resolver = giong::net::Resolver::new(giong::net::ResolverConfig::system()?);
            resolver.lookup_ip(name).await?;
            expect_denied(
                TcpStream::connect(("127.0.0.1", b)).await,
                Code::GrantDenied,
            );
            Ok::<_, io::Error>(())
        };
        under(g, || work).await.unwrap();
    });
}

#[test]
fn an_inner_grant_only_narrows() {
    giong::block_on(async {
        let (l, a) = listener();
        let (_l2, b) = listener();
        let accept = giong::spawn(async move { drop(l.accept().await.unwrap()) });
        let outer = Grant::builder("outer")
            .connect(&format!("127.0.0.1:{a}"))
            .connect(&format!("127.0.0.1:{b}"))
            .build()
            .unwrap();
        let inner = Grant::builder("inner")
            .connect(&format!("127.0.0.1:{a}"))
            .connect("127.0.0.1:9")
            .build()
            .unwrap();
        under(outer, || async {
            under(inner, || async {
                TcpStream::connect(("127.0.0.1", a)).await?;
                // The outer grant allows b, the inner one does not.
                let e = expect_denied(
                    TcpStream::connect(("127.0.0.1", b)).await,
                    Code::GrantDenied,
                );
                assert!(e.to_string().contains("\"inner\""), "{e}");
                // The inner grant allows 9, the outer one does not.
                let e = expect_denied(
                    TcpStream::connect(("127.0.0.1", 9)).await,
                    Code::GrantDenied,
                );
                assert!(e.to_string().contains("\"outer\""), "{e}");
                Ok(())
            })
            .await
        })
        .await
        .unwrap();
        accept.await.unwrap();
    });
}

/// Whichever of two grants is inside the other.
#[test]
fn every_grant_around_work_holds() {
    let grant = |label: &str| Grant::builder(label);
    let strict = grant("strict").connect("127.0.0.1:1");
    let lax = grant("lax").connect("127.0.0.1:*");
    let audit = grant("audit").audit().build().unwrap();
    let (strict, lax) = (strict.build().unwrap(), lax.build().unwrap());
    let ask = |port: u16| grant::check(Effect::connect(([127, 0, 0, 1], port).into()));
    let holds = |outer: &Grant, inner: &Grant| {
        let work = async {
            // Here, and in a task that this starts.
            let spawned = || async move { (ask(1).is_ok(), ask(2)) };
            for (allowed, refused) in [spawned().await, giong::spawn(spawned()).await.unwrap()] {
                assert!(allowed);
                let e = expect_denied(refused, Code::GrantDenied);
                assert!(e.to_string().contains(r#""strict""#), "{e}");
            }
            Ok::<_, io::Error>(())
        };
        giong::block_on(outer.scope(|| inner.scope(|| work))).unwrap();
    };
    holds(&strict, &lax);
    holds(&lax, &strict);
    holds(&strict, &audit);
}

/// An address that a granted name led to.
fn far(port: u16) -> SocketAddr {
    ([203, 0, 113, 7], port).into()
}

/// A connection that stays open remembers what the grants knew of its
/// address, so that it can go on when many others were looked up since. That
/// gives an address to no rule that did not have it.
#[test]
fn what_a_connection_remembers_of_its_address_is_what_a_lookup_gave() {
    let build = |label: &str| {
        let rules = Grant::builder(label)
            .connect("api.example.com:443")
            .connect("*.many.example.com:443")
            .connect("db.example.com:5432");
        rules.build().unwrap()
    };
    let ask = |port| grant::check(Effect::connect(far(port)));
    let other = build("other");
    let mut hosts = "203.0.113.7 api.example.com\n".to_owned();
    for i in 0..2100 {
        hosts += &format!("198.18.{}.{} h{i}.many.example.com\n", i / 250, i % 250 + 1);
    }
    let names = Resolver::new(ResolverConfig::parse("", &hosts));
    giong::block_on(under(build("tenant"), || async {
        KnownAddr::new(far(0).ip()).renew();
        expect_denied(ask(443), Code::GrantDenied);

        names.lookup_ip("api.example.com").await?;
        ask(443)?;
        let known = KnownAddr::new(far(0).ip());
        for i in 0..2100 {
            names.lookup_ip(&format!("h{i}.many.example.com")).await?;
        }
        expect_denied(ask(443), Code::GrantDenied);
        known.renew();
        ask(443)?;
        expect_denied(ask(5432), Code::GrantDenied);
        let inside = async {
            known.renew();
            expect_denied(ask(443), Code::GrantDenied);
            Ok(())
        };
        under(other, || inside).await
    }))
    .unwrap();
}

/// However many rules a name has.
#[test]
fn a_name_may_have_many_ports() {
    let ports = || 2000..2040;
    let grant = ports().fold(Grant::builder("ports"), |g, port| {
        g.connect(&format!("api.example.com:{port}"))
    });
    let names = Resolver::new(ResolverConfig::parse("", "203.0.113.7 api.example.com"));
    giong::block_on(under(grant.build().unwrap(), || async {
        names.lookup_ip("api.example.com").await?;
        for port in ports() {
            grant::check(Effect::connect(far(port)))?;
        }
        let r = grant::check(Effect::connect(far(2040)));
        expect_denied(r, Code::GrantDenied);
        Ok::<_, io::Error>(())
    }))
    .unwrap();
}

/// `::ffff:127.0.0.1` is 127.0.0.1 with another spelling: no rule for IPv6
/// addresses is one for it.
#[test]
fn an_ipv6_range_holds_no_ipv4_address() {
    giong::block_on(async {
        let (_l, port) = listener();
        // The second holds the addresses that these are written in.
        let grant = Grant::builder("v6").connect("[2000::/3]:*");
        let grant = grant.connect("[::fffe:0:0/95]:*").build();
        let work = async {
            grant::check(Effect::connect("[2001:db8::1]:443".parse().unwrap()))?;
            for ip in ["127.0.0.1", "::ffff:127.0.0.1"] {
                let ip: std::net::IpAddr = ip.parse().unwrap();
                expect_denied(TcpStream::connect((ip, port)).await, Code::GrantDenied);
            }
            Ok::<_, io::Error>(())
        };
        under(grant.unwrap(), || work).await.unwrap();
    });
}

/// What a refusal advises to add to the grant can be added to it, and allows
/// what was refused.
#[test]
fn the_rule_a_refusal_advises_allows_what_was_refused() {
    type Ask = Box<dyn Fn() -> io::Result<()>>;
    let names = "203.0.113.7 db.example.com\n2001:db8::1 db.example.com";
    let names = &Resolver::new(ResolverConfig::parse("", names));
    let named = |host, port| -> Ask { Box::new(move || check_name(host, port)) };
    let connect = |to: &str| -> Ask {
        let to = to.parse().unwrap();
        Box::new(move || grant::check(Effect::connect(to)))
    };
    let listen = |on: &str| -> Ask {
        let on = on.parse().unwrap();
        Box::new(move || grant::check(Effect::listen(on)))
    };
    // On macOS the directory is behind a link, which a rule may not name.
    let temp = std::env::temp_dir().canonicalize().unwrap();
    let here = &temp.join(format!("giong-advised-{}", std::process::id()));
    std::fs::create_dir_all(here.join("src")).unwrap();
    let program = std::env::current_exe().unwrap();
    let read = |path| -> Ask {
        let path = here.join(path);
        Box::new(move || grant::check(Effect::read(&path)))
    };
    let write = |path| -> Ask {
        let path = here.join(path);
        Box::new(move || grant::check(Effect::write(&path)))
    };
    // The names are looked up, for no port that is known.
    let looked_up = ["db.example.com", "2001:db8::1"].map(Err);
    let mut effects = vec![
        named("db.example.com", 5432),
        named("2001:db8::1", 5432),
        named("[2001:db8::1]", 5432),
        connect("203.0.113.7:443"),
        connect("[2001:db8::1]:443"),
        listen("127.0.0.1:8080"),
        listen("[::1]:8080"),
        Box::new(move || check_program(program.to_str().unwrap())),
    ];
    // On Windows no rule gives a file or a Unix socket yet, and none is advised.
    if cfg!(unix) {
        let to = temp.join("giong-none.sock");
        effects.extend([
            read("Cargo.toml"),
            write("Cargo.toml"),
            read("src/lib.rs"),
            Box::new(move || grant::check(Effect::connect_unix(&to))),
        ]);
    }
    let grant = Grant::builder("none").build().unwrap();
    let ask = |grant: &Grant, effect: &Result<Ask, &str>| {
        giong::block_on(under(grant.clone(), || async {
            match effect {
                Ok(ask) => ask(),
                Err(host) => names.lookup_ip(host).await.map(drop),
            }
        }))
    };
    for effect in &effects
        .into_iter()
        .map(Ok)
        .chain(looked_up)
        .collect::<Vec<_>>()
    {
        let e = expect_denied(ask(&grant, effect), Code::GrantDenied).to_string();
        let advised = e.split("add `").nth(1).unwrap_or_else(|| panic!("{e}"));
        let (rule, _) = advised.split_once('`').unwrap();
        let g = Grant::builder("advised").rules(rule).build();
        let g = g.unwrap_or_else(|why| panic!("{why}\nadvised by {e}"));
        ask(&g, effect).unwrap_or_else(|again| panic!("{again}\nadvised by {e}"));
    }
    std::fs::remove_dir_all(here).unwrap();
}

#[test]
#[cfg(unix)]
fn an_aborted_task_under_a_grant_leaves_nothing_behind() {
    giong::block_on(async {
        let before = giong::observe::worker_stats();
        let none = Grant::builder("none").build().unwrap();
        under(none, || async {
            // Parked on a read that never completes, then aborted.
            let (a, _b) = giong::net::UnixStream::pair()?;
            let task = giong::spawn(async move {
                let mut buf = vec![0u8; 16];
                a.read(std::mem::take(&mut buf)).await.0.map(drop)
            });
            giong::time::sleep(std::time::Duration::from_millis(10)).await;
            task.abort();
            assert!(task.await.is_err());
            Ok::<_, std::io::Error>(())
        })
        .await
        .unwrap();
        giong::time::sleep(std::time::Duration::from_millis(10)).await;
        let after = giong::observe::worker_stats();
        assert_eq!(after.tasks, before.tasks);
        assert_eq!(after.tracked_ops, before.tracked_ops);
        assert!(!giong::companion::active());
    });
}

#[test]
fn lane_closures_run_under_the_grant_and_what_they_start_too() {
    giong::Builder::new()
        .workers(2)
        .build()
        .unwrap()
        .run(|worker| async move {
            if worker != 0 {
                giong::shutdown_signal().await;
                return;
            }
            let handle = giong::handle();
            let none = Grant::builder("none").build().unwrap();
            let h = handle.clone();
            under(none, || async move {
                // A task a lane closure starts through a handle it was
                // given used to run with no grant at all.
                let (one, two) = (h.clone(), h.clone());
                let on = giong::spawn_blocking(move || {
                    one.spawn_on(1, || async {
                        let refused = TcpStream::connect("127.0.0.1:9").await;
                        error::code(&refused.unwrap_err())
                    })
                });
                let balanced = giong::spawn_compute(move || {
                    two.spawn_balanced(|| async {
                        let refused = TcpStream::connect("127.0.0.1:9").await;
                        error::code(&refused.unwrap_err())
                    })
                });
                let on = on.await.unwrap().await.unwrap();
                let balanced = balanced.await.unwrap().await.unwrap();
                assert_eq!(on, Some(Code::GrantDenied));
                assert_eq!(balanced, Some(Code::GrantDenied));
                Ok::<_, io::Error>(())
            })
            .await
            .unwrap();
            handle.shutdown();
        })
        .unwrap();
}

#[test]
fn listening_needs_a_rule() {
    giong::block_on(async {
        let g = Grant::builder("listen")
            .listen("127.0.0.1:0")
            .build()
            .unwrap();
        let none = Grant::builder("none").build().unwrap();
        under(none, || async {
            expect_denied(TcpListener::bind("127.0.0.1:0"), Code::GrantDenied);
            expect_denied(UdpSocket::bind("127.0.0.1:5353"), Code::GrantDenied);
            // A UDP socket on port 0 only sends: its sends are checked.
            let udp = UdpSocket::bind("127.0.0.1:0")?;
            let (res, _) = udp.send_to(vec![1u8], "127.0.0.1:9".parse().unwrap()).await;
            expect_denied(res, Code::GrantDenied);
            expect_denied(udp.connect("127.0.0.1:9"), Code::GrantDenied);
            Ok(())
        })
        .await
        .unwrap();
        under(g, || async {
            TcpListener::bind("127.0.0.1:0")?;
            expect_denied(TcpListener::bind("[::1]:0"), Code::GrantDenied);
            Ok(())
        })
        .await
        .unwrap();
    });
}

// giong::fs on Windows does not check grants yet (docs/design/capability-grants.md).
#[cfg(unix)]
#[test]
fn files_beneath_a_granted_directory_only() {
    let dir = scratch("files");
    let outside = scratch("files-outside");
    std::fs::write(dir.join("in.txt"), b"in").unwrap();
    std::fs::write(outside.join("secret.txt"), b"secret").unwrap();
    std::os::unix::fs::symlink(outside.join("secret.txt"), dir.join("link.txt")).unwrap();
    std::fs::create_dir(dir.join("rw")).unwrap();
    giong::block_on(async {
        let g = Grant::builder("files")
            .files(&dir, Access::ReadOnly)
            .files(dir.join("rw"), Access::ReadWrite)
            .build()
            .unwrap();
        let (dir, outside) = (dir.clone(), outside.clone());
        under(g, || async {
            assert_eq!(giong::fs::read(dir.join("in.txt")).await?, b"in");
            // `..` that stays inside is fine; one that leaves is not.
            assert_eq!(giong::fs::read(dir.join("rw/../in.txt")).await?, b"in");
            expect_denied(
                giong::fs::read(dir.join("../files-outside/secret.txt")).await,
                Code::GrantDenied,
            );
            expect_denied(
                giong::fs::read(outside.join("secret.txt")).await,
                Code::GrantDenied,
            );
            // Read-only where granted read-only.
            expect_denied(
                giong::fs::write(dir.join("new.txt"), &b"x"[..]).await,
                Code::GrantDenied,
            );
            giong::fs::write(dir.join("rw/new.txt"), &b"x"[..]).await?;
            giong::fs::remove_file(dir.join("rw/new.txt")).await?;
            // Write access granted beneath rw/ does not reach its parent
            // through `..`.
            expect_denied(
                giong::fs::write(dir.join("rw/../new.txt"), &b"x"[..]).await,
                Code::GrantDenied,
            );
            // An inner grant wider than the outer one: the outer still
            // holds, `..` or not.
            let inner = Grant::builder("wider")
                .files(&dir, Access::ReadOnly)
                .build()?;
            let dir2 = dir.clone();
            under(
                Grant::builder("rw only")
                    .files(dir.join("rw"), Access::ReadOnly)
                    .build()?,
                || async move {
                    under(inner, || async move {
                        expect_denied(
                            giong::fs::read(dir2.join("rw/../in.txt")).await,
                            Code::GrantDenied,
                        );
                        expect_denied(
                            giong::fs::read(dir2.join("in.txt")).await,
                            Code::GrantDenied,
                        );
                        Ok::<_, std::io::Error>(())
                    })
                    .await
                },
            )
            .await
            .map_err(|e| std::io::Error::other(format!("{e:?}")))?;
            expect_denied(
                giong::fs::remove_file(dir.join("in.txt")).await,
                Code::GrantDenied,
            );
            expect_denied(
                giong::fs::rename(dir.join("rw/x"), outside.join("x")).await,
                Code::GrantDenied,
            );
            // A link planted inside the granted tree that leads out of
            // it: the kernel refuses it during the open.
            #[cfg(unix)]
            expect_denied(
                giong::fs::read(dir.join("link.txt")).await,
                Code::GrantDenied,
            );
            Ok(())
        })
        .await
        .unwrap();
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&outside);
}

#[cfg(target_os = "linux")]
#[test]
fn processes_need_a_rule() {
    giong::block_on(async {
        let none = Grant::builder("none").build().unwrap();
        // Links on the way are followed, as `/bin` is on many systems.
        let run = Grant::builder("run").run("/bin/true").build().unwrap();
        under(none, || async {
            expect_denied(
                giong::process::Command::new("/bin/true").spawn().map(drop),
                Code::GrantDenied,
            );
            Ok(())
        })
        .await
        .unwrap();
        under(run, || async {
            let status = giong::process::Command::new("/bin/true")
                .spawn()?
                .wait()
                .await?;
            assert!(status.success());
            expect_denied(
                giong::process::Command::new("/bin/sh").spawn().map(drop),
                Code::GrantDenied,
            );
            Ok(())
        })
        .await
        .unwrap();
    });
}

#[cfg(feature = "unstable-grants")]
#[test]
fn secrets_go_only_where_they_are_bound() {
    giong::block_on(async {
        let (l, port) = listener();
        let accept = giong::spawn(async move {
            for _ in 0..2 {
                drop(l.accept().await.unwrap());
            }
        });
        let key = Secret::new("KEY", b"hunter2".to_vec());
        let other = Secret::new("OTHER", b"elsewhere".to_vec());
        assert!(!format!("{key:?}").contains("hunter2"));
        expect_denied(grant::secret("KEY"), Code::SecretDenied);
        let g = Grant::builder("secrets")
            .connect(&format!("localhost:{port}"))
            .connect(&format!("127.0.0.1:{port}"))
            .secret(&key, &format!("localhost:{port}"))
            .secret(&other, "api.example.com:443")
            .build()
            .unwrap();
        under(g.clone(), || async {
            let stream = TcpStream::connect(("localhost", port)).await?;
            let key = grant::secret("KEY")?;
            let seen = key.reveal_to(&stream, |b| b.to_vec())?;
            assert_eq!(seen, b"hunter2");
            // Bound elsewhere.
            let other = grant::secret("OTHER")?;
            expect_denied(other.reveal_to(&stream, |_| ()), Code::SecretDenied);
            // Not in the grant at all.
            expect_denied(grant::secret("NOPE"), Code::SecretDenied);
            // A stream connected by address: where it goes is not known.
            let by_addr = TcpStream::connect(("127.0.0.1", port)).await?;
            expect_denied(key.reveal_to(&by_addr, |_| ()), Code::SecretDenied);
            // An inner grant without the secret narrows it away.
            let inner = Grant::builder("inner").build().unwrap();
            under(inner, || async {
                expect_denied(grant::secret("KEY"), Code::SecretDenied);
                Ok::<_, io::Error>(())
            })
            .await?;
            Ok(())
        })
        .await
        .unwrap();
        // The refusals above, the one by the inner grant too.
        assert_eq!(g.stats().refused, 4);
        accept.await.unwrap();
    });
}

#[cfg(feature = "unstable-grants")]
#[test]
fn audit_mode_refuses_nothing_and_journals_it() {
    let _journal = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
    giong::block_on(async {
        let (l, port) = listener();
        let accept = giong::spawn(async move { drop(l.accept().await.unwrap()) });
        let g = Grant::builder("audit-journal").audit().build().unwrap();
        assert!(g.is_audit());
        let strict = Grant::builder("strict-journal").build().unwrap();
        under(g, || async {
            TcpStream::connect(("127.0.0.1", port)).await?;
            Ok(())
        })
        .await
        .unwrap();
        under(strict, || async {
            expect_denied(
                TcpStream::connect(("127.0.0.1", port)).await,
                Code::GrantDenied,
            );
            Ok(())
        })
        .await
        .unwrap();
        let decisions = grant::decisions();
        let target = format!("127.0.0.1:{port}");
        assert!(decisions.iter().any(|d| d.grant == "audit-journal"
            && d.target == target
            && d.verdict == Verdict::Audited));
        assert!(decisions.iter().any(|d| d.grant == "strict-journal"
            && d.target == target
            && d.verdict == Verdict::Refused));
        accept.await.unwrap();
    });
}

#[test]
fn bad_rules_fail_to_build() {
    for g in [
        Grant::builder("x").connect("no-port.example.com"),
        Grant::builder("x").connect("bad host:1"),
        Grant::builder("x").connect("10.0.0.0/40:*"),
        Grant::builder("x").listen("example.com:80"),
        Grant::builder("x").files("/does/not/exist/giong", Access::ReadOnly),
    ] {
        let e = g.build().unwrap_err();
        assert_eq!(code(&e), Some(Code::GrantInvalid), "{e}");
    }
}

#[cfg(feature = "unstable-grants")]
#[test]
fn live_grants_list_their_rules_and_decisions_can_be_read_without_taking_them() {
    let _journal = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
    let key = Secret::new("LIVE_KEY", b"never shown".to_vec());
    let g = Grant::builder("live-test")
        .connect("api.example.com:443")
        .connect("*.example.org:*")
        .connect("10.0.0.0/8:5432")
        .listen("127.0.0.1:8080")
        .secret(&key, "api.example.com:443")
        .build()
        .unwrap();
    let rules = g.rules();
    for want in [
        "connect api.example.com:443",
        "connect *.example.org:*",
        "connect 10.0.0.0/8:5432",
        "listen 127.0.0.1:8080",
    ] {
        assert!(rules.lines().any(|r| r == want), "{want:?} not in {rules}");
    }
    // The secret is no part of the text, and nowhere shown.
    assert!(!rules.contains("LIVE_KEY") && !format!("{g:?}").contains("never shown"));
    assert_eq!(g.secrets(), ["LIVE_KEY to api.example.com:443"]);
    assert!(grant::live().iter().any(|l| l.label() == "live-test"));
    giong::block_on(async {
        under(g, || async {
            expect_denied(
                TcpStream::connect("refused.example.net:80").await,
                Code::GrantDenied,
            );
            Ok::<_, io::Error>(())
        })
        .await
        .unwrap();
    });
    let seen = |ds: &[grant::Decision]| {
        ds.iter()
            .any(|d| d.grant == "live-test" && d.target.contains("refused.example.net"))
    };
    // Looking leaves the journal as it was; taking empties it.
    assert!(seen(&grant::recent_decisions()));
    assert!(seen(&grant::recent_decisions()));
    assert!(seen(&grant::decisions()));
    assert!(!seen(&grant::recent_decisions()));
    // Dropped everywhere: no longer live.
    assert!(!grant::live().iter().any(|l| l.label() == "live-test"));
}

/// Work under a grant sees what the journal has about itself, and takes
/// nothing out of it: the refusals are for whoever granted it.
#[cfg(feature = "unstable-grants")]
#[test]
fn granted_work_sees_its_own_part_of_the_journal() {
    let _journal = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
    /// Asks for a host, which some grant around refuses.
    fn ask(host: &str) {
        expect_denied(check_name(host, 1), Code::GrantDenied);
    }
    /// The hosts this test asked for, of `decisions`: other tests are refused
    /// things meanwhile.
    fn of(decisions: Vec<grant::Decision>) -> Vec<String> {
        let ours = decisions
            .into_iter()
            .filter(|d| matches!(&*d.grant, "journal" | "journal/journal"));
        let host = |d: grant::Decision| d.target.trim_end_matches(":1").to_owned();
        ours.map(host).collect()
    }
    // One label for all: it does not say whose an entry is.
    let build = |host: &str| {
        let grant = Grant::builder("journal").connect(&format!("{host}:1"));
        grant.build().unwrap()
    };
    let rules = |grants: Vec<Grant>| grants.iter().map(Grant::rules).collect::<String>();
    let (other, outer) = (build("other"), build("outer"));
    let audit = Grant::builder("journal").audit().build().unwrap();
    drop(grant::decisions());
    giong::block_on(async {
        let work = async {
            ask("by-other");
            Ok::<_, io::Error>(())
        };
        under(other.clone(), || work).await.unwrap();
        let work = async {
            assert!(of(grant::recent_decisions()).is_empty());
            ask("by-outer");
            let inside = async {
                assert!(of(grant::recent_decisions()).is_empty());
                // One the grant itself refuses, and one that the grant
                // around it does.
                ask("by-inner");
                ask("inner");
                assert_eq!(of(grant::decisions()), ["by-inner", "inner"]);
                assert_eq!(rules(grant::live()), "connect outer:1\nconnect inner:1\n");
                // The grant around is there to be used again: what it knows
                // of other work under it is still not for this work.
                let again = async {
                    assert_eq!(rules(grant::live()), "connect inner:1\nconnect outer:1\n");
                    assert_eq!(of(grant::decisions()), ["by-inner", "inner"]);
                    Ok::<_, io::Error>(())
                };
                let outer = grant::live().swap_remove(0);
                under(outer, || again).await?;
                Ok::<_, io::Error>(())
            };
            under(build("inner"), || inside).await?;
            // What work inside was refused is about this work too.
            for _ in 0..2 {
                assert_eq!(of(grant::decisions()), ["by-outer", "by-inner", "inner"]);
            }
            assert_eq!(rules(grant::live()), "connect outer:1\n");
            Ok(())
        };
        under(outer.clone(), || work).await.unwrap();
        // Nothing was taken. A grant in audit mode holds nobody to anything.
        let all = ["by-other", "by-outer", "by-inner", "inner"];
        assert_eq!(of(grant::recent_decisions()), all);
        let work = async {
            let live = rules(grant::live());
            for rule in ["connect other:1", "connect outer:1"] {
                assert!(live.lines().any(|r| r == rule), "{live}");
            }
            assert_eq!(of(grant::decisions()), all);
            assert!(of(grant::decisions()).is_empty());
            Ok::<_, io::Error>(())
        };
        under(audit, || work).await.unwrap();
    });
}

/// Work under a grant may build grants of its own, and names them as it
/// likes: what is said of them says inside which grant that was.
#[cfg(feature = "unstable-grants")]
#[test]
fn a_label_chosen_under_a_grant_says_so() {
    let _journal = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
    let build = |label: &str| Grant::builder(label).build().unwrap();
    let ask = |program: &str| {
        let r = check_program(program);
        expect_denied(r, Code::GrantDenied).to_string()
    };
    giong::block_on(async {
        let work = async {
            let own = build("tenant:b");
            assert_eq!(own.label(), "tenant:a/tenant:b");
            let inside = async {
                assert!(ask("forged").contains(r#"grant "tenant:a/tenant:b" refused"#));
                assert_eq!(build("deeper").label(), "tenant:a/tenant:b/deeper");
                Ok::<_, io::Error>(())
            };
            under(own.clone(), || inside).await?;
            Ok::<_, io::Error>(own)
        };
        let own = under(build("tenant:a"), || work).await.unwrap();
        let live = grant::live();
        assert!(live.iter().any(|g| g.label() == own.label()));
        assert!(!live.iter().any(|g| g.label() == "tenant:b"));
        let decided = grant::recent_decisions();
        let of = |target| decided.iter().find(|d| d.target == target).unwrap();
        assert_eq!(of("forged").grant, "tenant:a/tenant:b");
        // A grant in audit mode holds nobody to anything: a program that
        // audits all it does gives its grants the names it wants.
        let audit = Grant::builder("audit").audit().build().unwrap();
        let work = async { Ok::<_, io::Error>(build("tenant:b")) };
        let own = under(audit, || work).await.unwrap();
        assert_eq!(own.label(), "tenant:b");
    });
}

/// The same with a grant around several pieces of work, in whatever order one
/// of them puts the grants it is under: no label it chooses is that of
/// another's.
#[cfg(feature = "unstable-grants")]
#[test]
fn a_label_chosen_under_two_grants_says_so() {
    let _journal = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
    let build = |label: &str| Grant::builder(label).build().unwrap();
    fn ok<T>(value: T) -> io::Result<T> {
        Ok(value)
    }
    giong::block_on(async {
        let before = build("a, built before");
        let service = build("service");
        let work = async {
            let a = build("tenant:a");
            assert_eq!(a.label(), "service/tenant:a");
            assert_eq!(build("tenant:b").label(), "service/tenant:b");
            let forge = || async {
                assert_eq!(grant::live().len(), 2);
                let forged = build("tenant:b").label().to_owned();
                // The one around goes to the front when it is used again.
                let around = grant::live().swap_remove(0);
                let again = async { ok(build("tenant:b").label().to_owned()) };
                assert_eq!(under(around, || again).await?, forged);
                ok(forged)
            };
            let forged = under(a, forge).await?;
            assert_eq!(forged, "service/tenant:a/tenant:b");
            let forged = under(before, forge).await?;
            assert_eq!(forged, "a, built before/service/tenant:b");
            ok(())
        };
        under(service, || work).await.unwrap();

        // Work that builds one inside the other for ever.
        let mut within = giong::companion::MadeUnder::new();
        for _ in 0..100 {
            let next = async { ok(giong::companion::MadeUnder::new()) };
            let scope = within.call(|| under(build("job"), || next));
            within = scope.await.unwrap();
        }
        let last = within.call(|| build("job"));
        assert_eq!(last.label(), ["job"; 9].join("/"));
    });
}

/// A plug-in for everybody builds its grant once, in the work of whoever
/// called it first. What the others do under it is said to be theirs.
#[cfg(feature = "unstable-grants")]
#[test]
fn a_grant_built_in_the_work_of_another_says_whose_work_it_holds() {
    let _journal = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
    let build = |label: &str| Grant::builder(label).build().unwrap();
    let run = |[outer, inner]: [&Grant; 2], host: &'static str, own: &Grant| {
        let ask = || std::future::ready(check_name(host, 1).is_err());
        let work = outer.scope(|| inner.scope(|| own.scope(ask)));
        assert!(giong::block_on(work));
        let of = |d: &grant::Decision| d.target == format!("{host}:1");
        let decided: Vec<_> = grant::recent_decisions().into_iter().filter(of).collect();
        let [decision] = &decided[..] else {
            panic!("{decided:?}");
        };
        decision.grant.clone()
    };
    let lets = |label: &str| {
        let any = ["whose:1", "both:1", "own:1"].into_iter();
        let grant = any.fold(Grant::builder(label), |g, host| g.connect(host));
        grant.build().unwrap()
    };
    let (a, b) = (lets("tenant a"), lets("tenant b"));
    let shared = giong::block_on(a.scope(|| async { build("plug-in") }));
    assert_eq!(shared.label(), "tenant a/plug-in");
    // Twice the same grant is that grant once.
    assert_eq!(run([&b, &b], "whose", &shared), "tenant b/tenant a/plug-in");
    assert_eq!(run([&b, &a], "both", &shared), "tenant a/plug-in");
    // One that the program built for its work claims nothing.
    let own = build("job");
    assert_eq!(run([&b, &b], "own", &own), "job");
}

/// Of a name as long as somebody cares to send, the journal keeps the start.
#[cfg(feature = "unstable-grants")]
#[test]
fn the_journal_keeps_the_start_of_a_long_name() {
    let _journal = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
    let long = "\u{1ec5}".repeat(100_000);
    let label = format!("long {long}");
    let grant = Grant::builder(&label).build().unwrap();
    assert_eq!(grant.label(), label);
    giong::block_on(under(grant, || async {
        expect_denied(giong::fs::read(&long).await, Code::GrantDenied);
        let host = format!("{long}.example.com");
        expect_denied(TcpStream::connect((&*host, 443)).await, Code::GrantDenied);
        expect_denied(check_program(&long), Code::GrantDenied);
        Ok::<_, io::Error>(())
    }))
    .unwrap();
    let decided = grant::recent_decisions();
    let decided = decided.iter().filter(|d| d.grant.starts_with("long "));
    let mut ends = Vec::new();
    for d in decided {
        assert!(d.grant.len() < 1100 && d.target.len() < 1100, "{d:?}");
        assert!(d.grant.ends_with("... (300005 bytes)"), "{d:?}");
        ends.push(d.target.split_once("...").unwrap().1.to_owned());
    }
    assert_eq!(
        ends,
        [" (300000 bytes)", " (300016 bytes)", " (300000 bytes)"]
    );
}

/// What the parent of a test in a process of its own sets to the case the
/// child is to run.
#[cfg(feature = "unstable-grants")]
#[cfg(unix)]
const CASE: &str = "GIONG_GRANT_CASE";

/// The test `test` of this program as a process of its own, with a pipe for
/// what it writes on stderr.
#[cfg(feature = "unstable-grants")]
#[cfg(unix)]
fn child(test: &str) -> std::process::Child {
    std::process::Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env(CASE, test)
        // LeakSanitizer cannot look where there is no `/proc`.
        .env("ASAN_OPTIONS", "detect_leaks=0")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap()
}

/// Asks for programs under a grant in audit mode.
#[cfg(feature = "unstable-grants")]
#[cfg(unix)]
async fn audited(label: &str, programs: impl Iterator<Item = String>) -> io::Result<()> {
    let work = async {
        for program in programs {
            let _ = check_program(&program);
        }
        Ok(())
    };
    let audit = Grant::builder(label).audit().build()?;
    under(audit, || work).await
}

/// giong names the Unix sockets of granted work by descriptors in `/proc`:
/// where that is not there, what the grant allows is refused after all, and
/// that is counted and in the journal as every refusal is.
#[cfg(feature = "unstable-grants")]
#[cfg(target_os = "linux")]
#[test]
fn a_socket_refused_for_want_of_proc_is_in_the_journal() {
    use std::io::Read;

    const NO_ROOT: &str = "chroot is not permitted here";
    if std::env::var_os(CASE).is_none() {
        let mut child = child("a_socket_refused_for_want_of_proc_is_in_the_journal");
        let mut said = String::new();
        let mut stderr = child.stderr.take().unwrap();
        stderr.read_to_string(&mut said).unwrap();
        let passed = child.wait().unwrap().success();
        let root = format!("giong-grant-{}-no-proc", child.id());
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join(root));
        assert!(passed, "{said}");
        if said.contains(NO_ROOT) {
            eprintln!("skipped: {NO_ROOT}");
        }
        return;
    }
    let root = scratch("no-proc");
    let [socket, tenant] = ["conn/service", "tenant/run"].map(|at| root.join(at));
    std::fs::create_dir_all(&tenant).unwrap();
    // What the path of the service is in `root`, where it is there too.
    let there = root.join(socket.strip_prefix("/").unwrap());
    std::fs::create_dir_all(there.parent().unwrap()).unwrap();
    let _service = std::os::unix::net::UnixListener::bind(&there).unwrap();
    // Work that may put a link in the place of `tenant/run`.
    let _other = Grant::builder("other").files(root.join("tenant"), Access::ReadWrite);
    let _other = _other.build().unwrap();
    let grant = Grant::builder("tenant").files(&tenant, Access::ReadWrite);
    let grant = grant.connect_unix(&socket).build().unwrap();
    giong::block_on(async {
        // The rest of this process, which is this test, is in `root`.
        if let Err(e) = std::os::unix::fs::chroot(&root) {
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
            eprintln!("{NO_ROOT}");
            return;
        }
        std::env::set_current_dir("/").unwrap();
        // What is mounted beneath a directory cannot be told either.
        let here = socket.parent().unwrap();
        let e = Grant::builder("late").files(here, Access::ReadOnly);
        let e = e.build().unwrap_err();
        assert_eq!(code(&e), Some(Code::GrantInvalid), "{e}");
        assert!(e.to_string().contains("Fix: mount /proc"), "{e}");
        let (socket, new) = (&socket, &tenant.join("new"));
        let work = async {
            let connect = giong::net::UnixStream::connect(socket).await.err();
            let bind = giong::net::UnixListener::bind(new).err();
            for (e, what) in [
                (connect, format!("connect to {}", socket.display())),
                (bind, format!("bind a Unix socket at {}", new.display())),
            ] {
                let e = e.expect("the socket was reached without /proc").to_string();
                assert!(e.contains("GIONG-E0053"), "{e}");
                assert!(
                    e.contains(&format!("grant \"tenant\" refused to {what}: ")),
                    "{e}"
                );
            }
            Ok(())
        };
        under(grant.clone(), || work).await.unwrap();
        let journal = grant::recent_decisions();
        let told: Vec<_> = journal
            .iter()
            .map(|d| (&*d.grant, d.effect, &*d.target))
            .collect();
        let connect = ("tenant", "connect to", socket.to_str().unwrap());
        let bind = ("tenant", "bind a Unix socket at", new.to_str().unwrap());
        assert_eq!(told, [connect, bind]);
        let stats = grant.stats();
        assert_eq!((stats.allowed, stats.refused), (0, 2));
    });
}

/// How many cases of an audit are said on stderr is limited: work under a
/// grant that audits its own uses up none of what the program's are said by,
/// however many grants it builds, and in whatever order it puts them.
#[cfg(feature = "unstable-grants")]
#[cfg(unix)]
#[test]
fn work_under_a_grant_uses_up_only_its_own_lines_on_stderr() {
    use std::io::Read;

    if std::env::var_os(CASE).is_some() {
        giong::block_on(async {
            let library = Grant::builder("library").build()?;
            let work = async {
                for k in 0..3 {
                    let many = (0..1000).map(|i| format!("program {k} {i}"));
                    audited(&format!("own {k}"), many).await?;
                }
                let given = grant::live().remove(0);
                for k in 3..5 {
                    let own = Grant::builder("own").build()?;
                    let many = (0..1000).map(|i| format!("program {k} {i}"));
                    let again = || under(given.clone(), || audited("again", many));
                    under(own, again).await?;
                }
                Ok(())
            };
            under(library, || work).await?;
            audited("service", ["needed".to_owned()].into_iter()).await
        })
        .unwrap();
        return;
    }
    let mut child = child("work_under_a_grant_uses_up_only_its_own_lines_on_stderr");
    let mut said = String::new();
    let mut stderr = child.stderr.take().unwrap();
    stderr.read_to_string(&mut said).unwrap();
    assert!(child.wait().unwrap().success(), "{said}");
    let of = |grant: &str| {
        let label = format!(r#""grant":"{grant}"#);
        let lines = said.lines().filter(|l| l.contains(&label));
        let (end, rest): (Vec<_>, _) = lines.partition(|l| l.contains("1024 lines were written"));
        (rest.len(), end.len())
    };
    // The last says so for each label that had more: `own 1`, `own 2`, `again`.
    assert_eq!((of("library/"), of("service\"")), ((1024, 3), (1, 0)));
}

/// Nobody reads what an audit says on stderr: the work goes on.
#[cfg(feature = "unstable-grants")]
#[cfg(unix)]
#[test]
fn an_audit_outlives_whoever_reads_its_lines() {
    if std::env::var_os(CASE).is_some() {
        // The other end of stderr is closed by now.
        std::io::stdin().read_line(&mut String::new()).unwrap();
        giong::block_on(async {
            let programs = ["one", "two"].map(str::to_owned);
            audited("service", programs.into_iter()).await
        })
        .unwrap();
        // The harness has nothing to say on stderr either.
        std::process::exit(grant::decisions().len() as i32);
    }
    let mut child = child("an_audit_outlives_whoever_reads_its_lines");
    drop(child.stderr.take());
    drop(child.stdin.take());
    assert_eq!(child.wait().unwrap().code(), Some(2));
}

/// A root's metadata is checked against the root's path joined to the
/// relative one, not against the current directory (on macOS the stat is
/// made relative to the root's descriptor).
#[cfg(unix)]
#[test]
fn a_roots_metadata_is_checked_beneath_the_root() {
    let dir = scratch("root-meta");
    std::fs::write(dir.join("in.txt"), b"inside").unwrap();
    giong::block_on(async {
        let g = Grant::builder("root-meta")
            .files(&dir, Access::ReadOnly)
            .build()
            .unwrap();
        under(g, || async {
            let root = giong::fs::Root::new(&dir).await?;
            assert_eq!(root.metadata("in.txt").await?.len(), 6);
            Ok::<_, io::Error>(())
        })
        .await
        .unwrap();
    });
}
