//! `giong sandbox check <manifest> <learned>`: compares the effects a
//! learning run wrote (`GIONG_EFFECTS_LEARN=<learned>`) with the effect
//! manifest the service gives `Builder::effects`, for CI.
//!
//! Both files hold one rule per line, as `Grant::rules` writes them (see
//! `grant_rules.rs`). The comparison is lexical and follows the grant's own
//! matching: a learned effect is allowed when a manifest rule would allow it (a
//! directory beneath a granted one with as much access, a name a `*.suffix`
//! rule matches, a port a `*` rule takes, an address in a range).

use giong_json::json;

use super::Command;
use crate::args::Args;
use crate::code::Code;
use crate::grant_rules::{allows, parse, Line};
use crate::report::{Failure, Finding, Report, Severity};

pub const COMMAND: Command = Command {
    name: "sandbox",
    summary: "check the effects a learning run had against the service's effect manifest",
    usage: "giong sandbox check <manifest> <learned>\n\n\
            Fails when the learned file has an effect the manifest does not allow: the \
            service has started to touch a path, a port or a host its manifest does not \
            name, and the sealed process would refuse it. Make the learned file with a run \
            of the service or its tests under GIONG_EFFECTS_LEARN=<learned> (remove the \
            file first: each process adds its lines). Manifest rules that the run did not \
            use are listed too, without failing.\n\n\
            This is about the service while it runs. The sandbox around build scripts and \
            macros is --sandbox of giong check and the other commands that build.",
    flags: &[],
    max_words: 3,
    run,
};

fn run(args: &Args) -> Result<Report, Failure> {
    let (manifest, learned) = match args.words.as_slice() {
        [sub, m, l] if sub == "check" => (m, l),
        [sub, ..] if sub == "check" => {
            return Err(Failure::new(
                Code::USAGE,
                "giong sandbox check needs the manifest and the learned file",
                "write giong sandbox check effects.manifest effects.learned",
            ))
        }
        _ => {
            return Err(Failure::new(
                Code::USAGE,
                "giong sandbox has one command, check",
                "write giong sandbox check effects.manifest effects.learned",
            ))
        }
    };
    let rules = read_manifest(manifest)?;
    let effects = read(learned)?;
    let drift = compare(&rules, &effects);

    let mut r = Report::new("sandbox");
    for e in &drift.uncovered {
        r.push(
            Finding::new(
                Code::EFFECTS_DRIFT,
                Severity::Error,
                format!(
                    "the run had an effect the manifest does not allow: {}",
                    e.text
                ),
            )
            .detail("the sealed service would refuse it")
            .fix(format!(
                "if the service needs it, add `{}` to {manifest}; if it should not happen, \
                 find what asked for it",
                e.text
            ))
            .at(learned.as_str(), e.line, 1),
        );
    }
    for u in &drift.unused {
        r.push(
            Finding::new(
                Code::EFFECTS_UNUSED,
                Severity::Info,
                format!("the run did not use the manifest rule {}", u.text),
            )
            .fix(
                "remove it if no other path of the service needs it (a run of the tests may \
                 not reach every path)",
            )
            .at(manifest.as_str(), u.line, 1),
        );
    }
    if drift.uncovered.is_empty() {
        r.line(format!(
            "every one of the {} effects in {learned} is allowed by {manifest}",
            effects.len()
        ));
    }
    r.data("effects", json!(effects.len()));
    r.data("rules", json!(rules.len()));
    r.data(
        "uncovered",
        json!(drift.uncovered.iter().map(|e| &e.text).collect::<Vec<_>>()),
    );
    r.data(
        "unused",
        json!(drift.unused.iter().map(|e| &e.text).collect::<Vec<_>>()),
    );
    Ok(r)
}

fn read_manifest(path: &str) -> Result<Vec<Line>, Failure> {
    /// As many as a grant may have: a service does not start with more.
    const MOST_RULES: usize = 1024;
    let rules = read(path)?;
    if rules.len() > MOST_RULES {
        return Err(Failure::new(
            Code::EFFECTS_FILE,
            format!(
                "{path} has {} rules, and a grant takes at most {MOST_RULES}",
                rules.len()
            ),
            "name the directory that the others are in, a range of addresses, or `*.` and the end \
             of the names",
        ));
    }
    Ok(rules)
}

fn read(path: &str) -> Result<Vec<Line>, Failure> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        Failure::new(
            Code::EFFECTS_FILE,
            format!("{path} cannot be read: {e}"),
            "give the manifest the service passes to Builder::effects, and the file a run \
             under GIONG_EFFECTS_LEARN wrote",
        )
    })?;
    parse(&text).map_err(|(line, why)| {
        Failure::new(
            Code::EFFECTS_FILE,
            format!("line {line} of {path} is not a rule: {why}"),
            "write one rule per line, as Grant::rules prints them: connect host:port, \
             connect 10.0.0.0/8:5432, connect_private host:port, connect_unix /path, \
             listen 0.0.0.0:8080, files /dir read-only (or read-write), run /path/to/program; \
             a path with a space in it is in quotes",
        )
    })
}

struct Drift {
    /// Learned effects no manifest rule allows, each once.
    uncovered: Vec<Line>,
    /// Manifest rules no learned effect needed.
    unused: Vec<Line>,
}

fn compare(rules: &[Line], effects: &[Line]) -> Drift {
    let mut used = vec![false; rules.len()];
    let mut uncovered: Vec<Line> = Vec::new();
    for e in effects {
        let mut covered = false;
        for (i, r) in rules.iter().enumerate() {
            if allows(&r.rule, &e.rule) {
                used[i] = true;
                covered = true;
            }
        }
        if !covered && !uncovered.iter().any(|u| u.rule == e.rule) {
            uncovered.push(e.clone());
        }
    }
    let unused = rules
        .iter()
        .zip(used)
        .filter(|(_, used)| !used)
        .map(|(r, _)| r.clone())
        .collect();
    Drift { uncovered, unused }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drift(manifest: &str, learned: &str) -> (Vec<String>, Vec<String>) {
        let d = compare(&parse(manifest).unwrap(), &parse(learned).unwrap());
        (
            d.uncovered.into_iter().map(|l| l.text).collect(),
            d.unused.into_iter().map(|l| l.text).collect(),
        )
    }

    #[test]
    fn learned_effects_are_matched_as_the_grant_matches_them() {
        let manifest = "\
            # the service\n\
            files /srv/data read-write\n\
            files /etc/ssl read-only\n\
            listen 0.0.0.0:8080\n\
            connect *.example.com:443\n\
            connect db.internal:*\n\
            connect 10.0.0.0/8:5432\n\
            run /usr/bin/convert\n\
            connect_unix /run/app.sock\n";
        let learned = "\
            files /srv/data/cache read-write\n\
            files /etc/ssl/certs read-only\n\
            listen 0.0.0.0:8080\n\
            connect api.example.com:443\n\
            connect db.internal:5432\n\
            connect 10.1.2.3:5432\n\
            run /usr/bin/convert\n\
            connect_unix /run/app.sock\n";
        assert_eq!(drift(manifest, learned), (vec![], vec![]));
    }

    #[test]
    fn drift_is_found_and_unused_rules_listed() {
        let manifest = "files /srv/data read-only\nconnect *.example.com:443\nrun /bin/true\n";
        let learned = "\
            files /srv/data read-write\n\
            files /srv read-only\n\
            connect example.com:443\n\
            connect api.example.com:80\n\
            connect api.example.com:443\n\
            listen [::]:8080\n\
            listen [::]:8080\n";
        let (uncovered, unused) = drift(manifest, learned);
        assert_eq!(
            uncovered,
            [
                "files /srv/data read-write",
                "files /srv read-only",
                "connect example.com:443",
                "connect api.example.com:80",
                "listen [::]:8080",
            ]
        );
        // The read-only rule allowed none of the effects on its directory.
        assert_eq!(unused, ["files /srv/data read-only", "run /bin/true"]);
    }

    #[test]
    fn lookalike_paths_and_ranges_are_not_beneath() {
        let manifest = "files /srv/data read-write\nconnect 10.0.0.0/8:*\n";
        let learned = "files /srv/database read-only\nconnect 11.0.0.1:1\nconnect 10.0.0.0/7:*\n";
        let (uncovered, _) = drift(manifest, learned);
        assert_eq!(uncovered.len(), 3, "{uncovered:?}");
    }

    /// A name that led into a private network is no effect of a rule that does
    /// not say so.
    #[test]
    fn a_name_that_leads_inside_is_drift() {
        let learned = "connect_private db.internal:5432\nconnect a.example:443\n";
        let (uncovered, unused) = drift("connect *.internal:*\nconnect *.example:*\n", learned);
        assert_eq!(uncovered, ["connect_private db.internal:5432"]);
        assert_eq!(unused, ["connect *.internal:*"]);
        let manifest = "connect_private *.internal:*\nconnect_private *.example:443\n";
        assert_eq!(drift(manifest, learned), (vec![], vec![]));
    }

    #[test]
    fn a_file_that_is_no_manifest_names_its_line() {
        let file = std::env::temp_dir().join(format!("giong-cli-rules-{}", std::process::id()));
        std::fs::write(&file, "\n\nfiles /a writable\n").unwrap();
        let e = read(file.to_str().unwrap()).unwrap_err().to_string();
        // What a run learned may be longer than a manifest.
        std::fs::write(&file, "run /a\n".repeat(1025)).unwrap();
        assert_eq!(read(file.to_str().unwrap()).unwrap().len(), 1025);
        let long = read_manifest(file.to_str().unwrap()).unwrap_err();
        std::fs::remove_file(&file).unwrap();
        assert!(long.to_string().contains("has 1025 rules"), "{long}");
        assert!(e.contains("line 3 of "), "{e}");
        assert!(e.contains("the access is read-only or read-write"), "{e}");
    }
}
