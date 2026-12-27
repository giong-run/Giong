//! `giong dashboard`: the local dashboard in the browser, for the service
//! `giong dev` runs in this project (`giong dev --ui` starts the same).

use std::path::PathBuf;

use giong_json::json;

use super::routes::{BASE_FLAG, MCP_FLAG};
use super::Command;
use crate::args::{Args, Flag, Kind};
use crate::code::Code;
use crate::dashboard::{Dashboard, Target, PORT};
use crate::report::{Failure, Report};
use crate::service;

pub const COMMAND: Command = Command {
    name: "dashboard",
    summary: "open the local dashboard of the running service in the browser",
    usage: "giong dashboard [--port <n>] [--mcp <address>] [--base-url <url>] [--log <file>]\n\n\
            Serves a page on 127.0.0.1:7700 (or the first free port of the nine after it; \
            --port takes that port only) and prints its address, \
            http://127.0.0.1:7700/#t=<token>: the token is new on each start and the page's \
            API refuses requests without it (GIONG-E5051), so only the person who started it can \
            use it. The page shows the \
            service giong dev runs in this project: build state and the last error, the live \
            request log with status and time taken (bodies too when the router has giong-web's \
            Record middleware), routes with curl lines and an OpenAPI download, workers and \
            tasks by spawn line with a one-second profile, connection pools, the service's \
            warnings with their error pages, and a box to send requests. It reads what the \
            service already gives (its output, which giong dev keeps in .giong/dev.log, and its \
            giong-mcp): the service runs no extra code for it. `giong dev --ui` starts it \
            together with the service. Stop it with Ctrl-C.",
    flags: &[
        Flag {
            name: "port",
            kind: Kind::Value,
            help:
                "the port on 127.0.0.1 (default: 7700, or the first free one of the nine after it)",
        },
        MCP_FLAG,
        BASE_FLAG,
        Flag {
            name: "log",
            kind: Kind::Value,
            help: "the service's output to read, when giong dev does not run it",
        },
    ],
    max_words: 0,
    run,
};

fn run(args: &Args) -> Result<Report, Failure> {
    super::devctl::ask_here();
    let target = Target {
        root: service::project_root(),
        mcp: args.value("mcp").map(str::to_string),
        base_url: args.value("base-url").map(str::to_string),
        log: args.value("log").map(PathBuf::from),
    };
    if let Some(log) = &target.log {
        if !log.is_file() {
            return Err(Failure::new(
                Code::USAGE,
                format!("--log {} is not a file", log.display()),
                "give --log the file the service's output goes to",
            ));
        }
    }
    let d = listen(args.number("port")?, PORT, target)?;
    let url = d.url();
    let mut r = Report::new("dashboard");
    r.data("url", json!(url));
    if args.json() {
        // The one document, printed before the server blocks, so an agent
        // reads the address while the page is up.
        println!("{}", r.to_json());
    } else {
        eprintln!("giong dashboard: {url} (Ctrl-C stops it)");
    }
    d.serve();
    // Already printed: a second document would break `--json`.
    Ok(r.quiet())
}

/// How many ports from the default one are tried, as `giong dev --ui` does.
const TRIES: u16 = 10;

/// Binds the port asked for, or without one the first free port of
/// `default` and the nine after it.
fn listen(asked: Option<u16>, default: u16, target: Target) -> Result<Dashboard, Failure> {
    let (port, bound) = match asked {
        Some(p) => (p, Dashboard::bind(p, target)),
        None => (default, Dashboard::bind_near(default, TRIES, target)),
    };
    bound.map_err(|e| {
        let at = match asked {
            Some(p) => format!("127.0.0.1:{p} is in use"),
            None => format!(
                "127.0.0.1:{port} and the {} ports after it are in use",
                TRIES - 1
            ),
        };
        if e.kind() == std::io::ErrorKind::AddrInUse {
            Failure::new(
                Code::DASHBOARD_PORT_IN_USE,
                at,
                "another dashboard may be open already (giong dev --ui starts one); open it, \
                 or pick another port with --port",
            )
        } else {
            Failure::new(
                Code::DASHBOARD_FAILED,
                format!("the dashboard cannot listen on 127.0.0.1:{port}: {e}"),
                "pick another port with --port",
            )
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With the default port taken, the next free one of the nine after it
    /// serves, as with giong dev --ui; a port asked for is that port or none.
    #[test]
    fn a_taken_default_port_moves_on_and_an_asked_one_does_not() {
        // A free pair of ports in this test's own range, not 7700.
        let (held, base) = (18_640..18_690)
            .find_map(|p| {
                let l = std::net::TcpListener::bind(("127.0.0.1", p)).ok()?;
                std::net::TcpListener::bind(("127.0.0.1", p + 1))
                    .ok()
                    .map(|_| (l, p))
            })
            .expect("two free ports");
        let d = listen(None, base, Target::default()).unwrap();
        // One of the nine ports after the held one, and not the held one.
        // Usually the very next; not always, as the port found free above
        // is not this test's to keep until `listen` binds it (the fallback
        // job of the merge queue once found it taken, #903).
        let url = d.url();
        let port: u16 = url
            .strip_prefix("http://127.0.0.1:")
            .and_then(|rest| rest.split('/').next())
            .and_then(|port| port.parse().ok())
            .unwrap_or_else(|| panic!("{url}"));
        assert!((base + 1..base + TRIES).contains(&port), "{url}");
        drop(d);
        let e = listen(Some(base), base, Target::default()).err().unwrap();
        assert_eq!(e.code, Code::DASHBOARD_PORT_IN_USE);
        drop(held);
    }
}
