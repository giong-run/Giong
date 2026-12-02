//! Capability grants on task scopes (`unstable-grants`): each effect allowed
//! and refused, narrowing, inheritance into spawned tasks, DNS rebinding,
//! symbolic links out of a granted directory, secrets, audit mode.
#![cfg(feature = "unstable-grants")]

use std::io;
#[cfg(unix)]
use std::path::PathBuf;

use giong::error::{self, Code};
use giong::grant::{self, Access, Grant, Secret, Verdict};
use giong::net::{TcpListener, TcpStream, UdpSocket};
use giong::task::{Scope, TaskGroup};

fn code(e: &io::Error) -> Option<Code> {
    error::code(e)
}

fn expect_denied<T: std::fmt::Debug>(r: io::Result<T>, code_wanted: Code) -> io::Error {
    let e = r.expect_err("the grant should have refused this");
    assert_eq!(code(&e), Some(code_wanted), "{e}");
    assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
    e
}

/// Taken by the tests that read the journal: `grant::decisions` empties
/// it, so two such tests at once would take each other's decisions.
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
        Scope::new()
            .grant(by_name.clone())
            .run(async {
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
            .connect_net("127.0.0.0/8", Some(port))
            .build()
            .unwrap();
        Scope::new()
            .grant(by_net)
            .run(async {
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
        assert!(grant::current().is_none());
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
        Scope::new()
            .grant(g)
            .run(async {
                let e = expect_denied(
                    giong::net::lookup_host("app.localhost:80").await,
                    Code::GrantDenied,
                );
                assert!(e.to_string().contains("rebinding"), "{e}");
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

#[test]
fn an_inner_grant_only_narrows() {
    giong::block_on(async {
        let (l, a) = listener();
        let (_l2, b) = listener();
        let accept = giong::spawn(async move { drop(l.accept().await.unwrap()) });
        let outer = Grant::builder("outer")
            .connect_net("127.0.0.1", Some(a))
            .connect_net("127.0.0.1", Some(b))
            .build()
            .unwrap();
        let inner = Grant::builder("inner")
            .connect_net("127.0.0.1", Some(a))
            .connect_net("127.0.0.1", Some(9))
            .build()
            .unwrap();
        Scope::new()
            .grant(outer)
            .run(async {
                Scope::new()
                    .grant(inner)
                    .run(async {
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

#[test]
fn spawned_tasks_and_task_groups_inherit_the_grant() {
    giong::block_on(async {
        let none = Grant::builder("none").build().unwrap();
        Scope::new()
            .grant(none)
            .run(async {
                // A plain spawn cannot leave the grant.
                let spawned = giong::spawn(async { TcpStream::connect("127.0.0.1:9").await });
                expect_denied(spawned.await.unwrap(), Code::GrantDenied);
                let mut group = TaskGroup::new();
                group.spawn(async { TcpStream::connect("127.0.0.1:9").await.map(drop) });
                expect_denied(group.join_next().await.unwrap().unwrap(), Code::GrantDenied);
                // Nor can a task spawned by a spawned task.
                let nested = giong::spawn(async {
                    giong::spawn(async { TcpStream::connect("127.0.0.1:9").await })
                        .await
                        .unwrap()
                });
                expect_denied(nested.await.unwrap(), Code::GrantDenied);
                Ok(())
            })
            .await
            .unwrap();
        // Outside the scope, nothing is inherited any more.
        assert!(grant::current().is_none());
    });
}

#[test]
#[cfg(unix)]
fn an_aborted_task_under_a_grant_leaves_nothing_behind() {
    giong::block_on(async {
        let before = giong::observe::worker_stats();
        let none = Grant::builder("none").build().unwrap();
        Scope::new()
            .grant(none)
            .run(async {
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
        assert!(grant::current().is_none());
    });
}

#[test]
fn tasks_sent_to_another_worker_inherit_the_grant() {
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
            Scope::new()
                .grant(none)
                .run(async move {
                    let remote = h.spawn_on(1, || async {
                        let refused = TcpStream::connect("127.0.0.1:9").await;
                        error::code(&refused.unwrap_err())
                    });
                    assert_eq!(remote.await.unwrap(), Some(Code::GrantDenied));
                    Ok::<_, io::Error>(())
                })
                .await
                .unwrap();
            handle.shutdown();
        })
        .unwrap();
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
            Scope::new()
                .grant(none)
                .run(async move {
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
            .listen("127.0.0.1:*")
            .build()
            .unwrap();
        let none = Grant::builder("none").build().unwrap();
        Scope::new()
            .grant(none)
            .run(async {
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
        Scope::new()
            .grant(g)
            .run(async {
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
        Scope::new()
            .grant(g)
            .run(async {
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
                Scope::new()
                    .grant(
                        Grant::builder("rw only")
                            .files(dir.join("rw"), Access::ReadOnly)
                            .build()?,
                    )
                    .run(async move {
                        Scope::new()
                            .grant(inner)
                            .run(async move {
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
                    })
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
                // it: the kernel refuses it during the open (Linux).
                #[cfg(target_os = "linux")]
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
        let run = Grant::builder("run").run("true").build().unwrap();
        Scope::new()
            .grant(none)
            .run(async {
                expect_denied(
                    giong::process::Command::new("true").spawn().map(drop),
                    Code::GrantDenied,
                );
                Ok(())
            })
            .await
            .unwrap();
        Scope::new()
            .grant(run)
            .run(async {
                let status = giong::process::Command::new("true").spawn()?.wait().await?;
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
            .connect_net("127.0.0.1", Some(port))
            .secret(&key, &format!("localhost:{port}"))
            .secret(&other, "api.example.com:443")
            .build()
            .unwrap();
        Scope::new()
            .grant(g)
            .run(async {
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
                Scope::new()
                    .grant(inner)
                    .run(async {
                        expect_denied(grant::secret("KEY"), Code::SecretDenied);
                        Ok::<_, io::Error>(())
                    })
                    .await?;
                Ok(())
            })
            .await
            .unwrap();
        accept.await.unwrap();
    });
}

#[test]
fn audit_mode_refuses_nothing_and_journals_it() {
    let _journal = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
    giong::block_on(async {
        let (l, port) = listener();
        let accept = giong::spawn(async move { drop(l.accept().await.unwrap()) });
        let g = Grant::builder("audit-journal").audit().build().unwrap();
        assert!(g.is_audit());
        let strict = Grant::builder("strict-journal").build().unwrap();
        Scope::new()
            .grant(g)
            .run(async {
                TcpStream::connect(("127.0.0.1", port)).await?;
                Ok(())
            })
            .await
            .unwrap();
        Scope::new()
            .grant(strict)
            .run(async {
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
        Grant::builder("x").connect_net("10.0.0.0/40", None),
        Grant::builder("x").listen("example.com:80"),
        Grant::builder("x").files("/does/not/exist/giong", Access::ReadOnly),
    ] {
        let e = g.build().unwrap_err();
        assert_eq!(code(&e), Some(Code::InvalidConfig), "{e}");
    }
}

#[test]
fn live_grants_list_their_rules_and_decisions_can_be_read_without_taking_them() {
    let _journal = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
    let key = Secret::new("LIVE_KEY", b"never shown".to_vec());
    let g = Grant::builder("live-test")
        .connect("api.example.com:443")
        .connect("*.example.org:*")
        .connect_net("10.0.0.0/8", Some(5432))
        .listen("127.0.0.1:8080")
        .secret(&key, "api.example.com:443")
        .build()
        .unwrap();
    let rules = g.rules();
    for want in [
        "connect api.example.com:443",
        "connect *.example.org:*",
        "connect_net 10.0.0.0/8 port 5432",
        "listen 127.0.0.1:8080",
        "secret LIVE_KEY to api.example.com:443",
    ] {
        assert!(rules.iter().any(|r| r == want), "{want:?} not in {rules:?}");
    }
    assert!(!rules.concat().contains("never shown"));
    assert!(grant::live().iter().any(|l| l.label() == "live-test"));
    giong::block_on(async {
        Scope::new()
            .grant(g)
            .run(async {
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
        Scope::new()
            .grant(g)
            .run(async {
                let root = giong::fs::Root::new(&dir).await?;
                assert_eq!(root.metadata("in.txt").await?.len(), 6);
                Ok::<_, io::Error>(())
            })
            .await
            .unwrap();
    });
}
