//! The process's effect manifest: a [`Grant`] given to
//! [`Builder::effects`](crate::Builder::effects), which
//! [`seal`](super::seal) turns into kernel rules (Landlock paths and ports)
//! and giong checks before the seal.
//!
//! One per process, like the seal: the Landlock domain covers every thread.
//!
//! The start-up layers (the ring's operations, the open filters, and at the
//! seal seccomp's checks of open flags) judge operations by
//! [`FileAccess`], not by path. When the manifest grants a directory more
//! than the sandbox's `FileAccess` (writing beneath `/srv/data` in a
//! read-only sandbox), those layers take the wider access and Landlock
//! keeps it to the directory at the seal. That needs a Landlock that covers
//! every thread (ABI 8): without it, [`Sandbox::require`] fails here and
//! [`Sandbox::best_effort`] keeps the sandbox's `FileAccess`, so the
//! directory gets only what the sandbox allows everywhere.

use std::io;
use std::sync::OnceLock;

use super::{FileAccess, Mode, Sandbox};
use crate::error::{Code, Error};
use crate::grant::{Access, Grant};

pub(crate) struct Effects {
    pub(crate) grant: Grant,
    /// The sandbox's own [`FileAccess`]: what is allowed outside the
    /// manifest's directories.
    pub(crate) baseline: FileAccess,
}

static EFFECTS: OnceLock<Effects> = OnceLock::new();

/// The process's manifest, once a runtime with one was configured.
pub(crate) fn get() -> Option<&'static Effects> {
    EFFECTS.get()
}

fn level(access: Access) -> FileAccess {
    match access {
        Access::ReadOnly => FileAccess::ReadOnly,
        _ => FileAccess::ReadWrite,
    }
}

/// Records `grant` as the process's manifest and widens `sandbox`'s
/// [`FileAccess`] to what the start-up layers must let through for it.
pub(crate) fn install(grant: &Grant, sandbox: &mut Sandbox) -> io::Result<()> {
    let baseline = match EFFECTS.get() {
        Some(e) if e.grant.same(grant) => e.baseline,
        Some(_) => {
            return Err(Error::new(
                Code::SandboxConflict,
                "another runtime of this process already has an effect manifest, and the \
                 kernel rules of the seal cover the whole process",
                "give every runtime of the process the same Grant (clone it), or start the \
                 other runtime in its own process",
            )
            .into())
        }
        None => sandbox.files,
    };
    let wanted = grant.widest_files().map(level).unwrap_or(baseline);
    // Elsewhere giong's own check is the only layer, and it reads the
    // manifest itself.
    if wanted > baseline && sandbox.mode != Mode::Audit && cfg!(target_os = "linux") {
        if landlock_covers_threads() {
            sandbox.files = wanted;
        } else if sandbox.mode == Mode::Require {
            return Err(Error::new(
                Code::SandboxUnavailable,
                format!(
                    "the effect manifest grants directories FileAccess::{wanted:?} beyond the \
                     sandbox's FileAccess::{baseline:?}, and only Landlock (ABI 8, which covers \
                     every thread) can keep that to those directories; this kernel's cannot"
                ),
                "run on a kernel with Landlock ABI 8 (Linux 7.0), widen the sandbox's \
                 FileAccess itself, or use Sandbox::best_effort",
            )
            .into());
        } else {
            eprintln!(
                "giong: the effect manifest's directories get only FileAccess::{baseline:?} \
                 (Sandbox::best_effort): this kernel's Landlock cannot keep FileAccess::{wanted:?} \
                 to them"
            );
        }
    }
    let _ = EFFECTS.set(Effects {
        grant: grant.clone(),
        baseline,
    });
    Ok(())
}

#[cfg(target_os = "linux")]
fn landlock_covers_threads() -> bool {
    matches!(super::landlock::abi(), Ok(abi) if abi >= super::landlock::TSYNC_ABI)
}

#[cfg(not(target_os = "linux"))]
fn landlock_covers_threads() -> bool {
    false
}
