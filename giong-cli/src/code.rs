//! The codes the `giong` command reports: `GIONG-E5000` to `GIONG-E5099`.
//!
//! Ranges (one owner each, so work in parallel never collides):
//!
//! | Codes | Owner (thread) | Commands |
//! |---|---|---|
//! | E5000-E5029 | A | the command itself, `doctor`, `check`, `explain`, `clean`, `mcp`, `dev`, `sandbox` |
//! | E5030-E5039, E5078, E5080-E5088 | B | `new`, `ai`, `fix` (E5078 is also `check`'s) |
//! | E5040-E5049 | C | `db`, config |
//! | E5050-E5054 | D | `routes`, `openapi`, dashboard |
//! | E5055-E5059 | C | `top`, the giong-mcp client (`service.rs`) |
//! | E5060-E5064, E5077 | C | `bench` |
//! | E5052, E5089 | | the build sandbox (`src/buildbox/`) |
//! | E5065-E5069 | D | recording |
//! | E5070-E5076, E5079 | C | `image` |
//! | E5090-E5098 | | `upgrade`, the release checks of `doctor` |
//! | E5099 | gateway | `gateway`, `serve` (their own errors are giong-gateway's, E4400-E4449) |
//!
//! Findings may also carry the runtime's own codes (`GIONG-E0001` when io_uring
//! is blocked, for example): [`Code::runtime`] makes one. Every code here has a
//! page `docs/errors/E50xx.md` and a row in `docs/errors/README.md`, checked by
//! the tests below (the runtime's `tests/error_docs.rs` leaves E50xx to them).

use std::fmt;

/// A `GIONG-Exxxx` code with its one-line summary.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Code {
    number: u16,
    name: &'static str,
    summary: &'static str,
}

macro_rules! codes {
    ($($konst:ident = $number:literal, $name:literal, $summary:literal;)*) => {
        impl Code {
            $(
                #[doc = $summary]
                pub const $konst: Code = Code { number: $number, name: $name, summary: $summary };
            )*
        }
        /// Every code of the command, in order.
        pub const ALL: &[Code] = &[$(Code::$konst),*];
    };
}

codes! {
    USAGE = 5000, "Usage", "the command line is not valid";
    NOT_A_PROJECT = 5001, "NotAProject", "no Cargo project here";
    CARGO_FAILED = 5002, "CargoFailed", "cargo could not be run";
    RUST_TOO_OLD = 5003, "RustTooOld", "the Rust compiler is too old";
    TOKIO_CRATE = 5004, "TokioCrate", "a dependency needs the Tokio runtime";
    UNKNOWN_CODE = 5005, "UnknownCode", "no such error code";
    BLOCKING_CALL = 5006, "BlockingCall", "a blocking call inside a worker";
    HOST_NAME_BIND = 5007, "HostNameBind", "binding a host name";
    BORROW_ACROSS_AWAIT = 5008, "BorrowAcrossAwait", "a RefCell borrow held across an await";
    BUILD_FAILED = 5009, "BuildFailed", "the code does not compile";
    LINT = 5010, "Lint", "clippy has a finding";
    DISK_USED = 5011, "DiskUsed", "build directories use a lot of disk";
    SLOW_DEBUG_INFO = 5012, "SlowDebugInfo", "the dev profile writes full debug information";
    OPEN_FILES_LIMIT = 5013, "OpenFilesLimit", "the open-files limit is low";
    PORT_IN_USE = 5014, "PortInUse", "the port is in use";
    DOCKER_SECCOMP = 5015, "DockerSeccomp", "Docker blocks io_uring";
    ENV_MISSING = 5016, "EnvMissing", "a variable from .env.example is not set";
    SERVICE_EXITED = 5017, "ServiceExited", "the service stopped";
    SERVICE_NOT_READY = 5018, "ServiceNotReady", "the service did not start listening";
    MCP_UNREACHABLE = 5019, "McpUnreachable", "the service's giong-mcp does not answer";
    WATCH_LIMIT = 5020, "WatchLimit", "too many files to watch";
    NO_LINKER = 5021, "NoLinker", "no linker found";
    DEV_RUNNING = 5022, "DevRunning", "giong dev already serves this project";
    COMPILER_WARNING = 5023, "CompilerWarning", "the compiler has a warning";
    LISTENS_ON_NETWORK = 5024, "ListensOnNetwork", "the service would listen on every network interface";
    STORE_UNUSABLE = 5025, "StoreUnusable", "the build store cannot share a build";
    EFFECTS_DRIFT = 5026, "EffectsDrift", "the service had an effect its manifest does not allow";
    EFFECTS_UNUSED = 5027, "EffectsUnused", "the learning run did not use a manifest rule";
    EFFECTS_FILE = 5028, "EffectsFile", "a manifest or learned file cannot be read";
    DEV_WAIT_TIMEOUT = 5029, "DevWaitTimeout", "the build of the files did not serve or fail in time";
    BAD_NAME = 5030, "BadProjectName", "the project name is not valid";
    TARGET_NOT_EMPTY = 5031, "TargetNotEmpty", "the directory for the new project is not empty";
    BAD_TEMPLATE_CHOICE = 5032, "BadTemplateChoice", "the template does not offer that choice";
    WRITE_FAILED = 5033, "WriteFailed", "a file of the project could not be written";
    WINDOWS_LIMITED = 5034, "WindowsLimited", "the project's crates do not build on Windows";
    BAD_GIONG_PATH = 5035, "BadGiongPath", "--giong-path is not a giong checkout";
    AGENT_FILE_FOREIGN = 5036, "AgentFileForeign", "an agent file exists that giong did not write";
    MCP_JSON_INVALID = 5037, "McpJsonInvalid", ".mcp.json is not valid JSON";
    VERSION_MISMATCH = 5038, "VersionMismatch", "the project uses another giong version than this command";
    NOT_GIONG_PROJECT = 5039, "NotGiongProject", "the project does not depend on giong";
    NO_CONTAINER_RUNTIME = 5040, "NoContainerRuntime", "neither Docker nor Podman answers";
    DB_NOT_READY = 5041, "DbNotReady", "the database does not answer queries";
    DB_URL = 5042, "DbUrl", "no usable database URL";
    MIGRATION_CHANGED = 5043, "MigrationChanged", "an applied migration was changed";
    MIGRATION_FAILED = 5044, "MigrationFailed", "a migration failed";
    MIGRATION_NAME = 5045, "MigrationName", "a migration file is not valid";
    DB_CLIENT_MISSING = 5046, "DbClientMissing", "no database client to run the SQL";
    MIGRATION_UNKNOWN = 5047, "MigrationUnknown", "the database has a migration the project does not";
    DB_NOT_MANAGED = 5048, "DbNotManaged", "the database was not started by giong db up";
    DB_START_FAILED = 5049, "DbStartFailed", "the database container could not start";
    RECORD_SECRET = 5050, "RecordSecret", "a recorded value looks like a secret";
    DASHBOARD_TOKEN = 5051, "DashboardToken", "the dashboard refused a request without its token";
    BUILD_SANDBOX = 5052, "BuildSandbox", "the build sandbox cannot be used here";
    DASHBOARD_PORT_IN_USE = 5053, "DashboardPortInUse", "the dashboard's port is in use";
    DASHBOARD_FAILED = 5054, "DashboardFailed", "the dashboard could not do what the page asked";
    WORKER_BLOCKED = 5055, "WorkerBlocked", "a worker of the service is stuck in one task";
    SERVICE_WARNING = 5056, "ServiceWarning", "the service reports a warning";
    NO_SERVICE = 5057, "NoService", "no running service to ask";
    MCP_NO_TOOL = 5058, "McpNoTool", "the service's giong-mcp lacks a tool";
    MCP_TOOL_ERROR = 5059, "McpToolError", "the service's giong-mcp refused a call";
    BENCH_TARGET = 5060, "BenchTarget", "the service to measure cannot be reached";
    BENCH_AGAINST = 5061, "BenchAgainst", "the build to compare against cannot be made";
    BENCH_GENERATOR_BEHIND = 5062, "BenchGeneratorBehind", "the load generator fell behind its schedule";
    BENCH_ERRORS = 5063, "BenchErrors", "requests failed during the benchmark";
    BENCH_REGRESSION = 5064, "BenchRegression", "the change is slower than the build it is compared with";
    NO_RECORDING = 5065, "NoRecording", "no recorded requests to use";
    RECORDED_CASE_FAILED = 5066, "RecordedCaseFailed", "a recorded case answers differently";
    RECORDING_INVALID = 5067, "RecordingInvalid", "a recording cannot be read or used";
    RECORD_VALUE_MISSING = 5068, "RecordValueMissing", "a recorded case needs a value that is not set";
    REPLAY_UNREACHABLE = 5069, "ReplayUnreachable", "the service to replay against does not answer";
    IMAGE_TARGET = 5070, "ImageTarget", "the service cannot be built for Linux here";
    IMAGE_LIBRARIES = 5071, "ImageLibraries", "the shared libraries of the binary cannot be found";
    IMAGE_NO_CERTS = 5072, "ImageNoCerts", "no CA certificates to put in the image";
    IMAGE_ADD = 5073, "ImageAdd", "a file to add to the image is not usable";
    IMAGE_LOAD = 5074, "ImageLoad", "the image could not be loaded into Docker or Podman";
    IMAGE_PUSH = 5075, "ImagePush", "the image could not be pushed to the registry";
    IMAGE_TAG = 5076, "ImageTag", "the image name or tag is not valid";
    BENCH_DEBUG_BUILD = 5077, "BenchDebugBuild", "the service measured is a debug build";
    NOT_FORMATTED = 5078, "NotFormatted", "files are not formatted as cargo fmt writes them";
    FIX_DIRTY = 5080, "FixDirty", "the project has changes that are not committed";
    FIX_FAILED = 5081, "FixFailed", "cargo could not apply its fixes";
    FIX_CONFLICT = 5082, "FixConflict", "a fix no longer matches the code";
    TEST_FAILED = 5083, "TestFailed", "a test failed";
    DRIVER_NOT_HERE = 5084, "DriverNotHere", "the tests could not run on every driver";
    NEXTEST_MISSING = 5085, "NextestMissing", "cargo-nextest is not installed";
    TEST_TIMEOUT = 5086, "TestTimeout", "the tests took longer than the time limit";
    GIT_INIT_FAILED = 5087, "GitInitFailed", "git init failed in the new project";
    DOTENV_BUILD_SETTING = 5088, "DotenvBuildSetting", ".env sets a cargo or rustc setting";
    BUILD_REFUSED = 5089, "BuildRefused", "the build sandbox refused what a crate did at build time";
    GIONG_OUTDATED = 5090, "GiongOutdated", "a newer giong release is out";
    GIONG_MIXED = 5091, "GiongMixed", "the project's giong crates are on different releases";
    CLI_OUTDATED = 5092, "CliOutdated", "this giong command is older than the newest release";
    UPGRADE_TARGET = 5093, "UpgradeTarget", "the version to move to is not a release giong upgrade can move to";
    MSRV_BELOW_TARGET = 5094, "MsrvBelowTarget", "the project's rust-version is below what the release needs";
    PINNED_VERSION = 5095, "PinnedVersion", "a giong dependency is pinned to a version";
    SELF_UPDATE = 5096, "SelfUpdateFailed", "giong upgrade --self could not replace this command";
    RELEASE_UNKNOWN = 5097, "ReleaseUnknown", "the newest giong release could not be looked up";
    MANIFEST_SHAPE = 5098, "ManifestShape", "a giong dependency is written in a form giong upgrade cannot edit";
    GATEWAY_MISSING = 5099, "GatewayMissing", "the giong-gateway command is not installed";
}

impl Code {
    /// One of the runtime's codes (`GIONG-E0001`...), for a finding about it.
    pub const fn runtime(number: u16, summary: &'static str) -> Code {
        Code {
            number,
            name: "",
            summary,
        }
    }

    /// The number, such as 5000.
    #[cfg(test)]
    pub fn number(self) -> u16 {
        self.number
    }

    /// The one-line summary.
    #[cfg(test)]
    pub fn summary(self) -> &'static str {
        self.summary
    }

    /// The page that explains it, for the version of this command.
    pub fn url(self) -> String {
        format!(
            "https://github.com/giong-run/Giong/blob/v{}/docs/errors/E{:04}.md",
            env!("CARGO_PKG_VERSION"),
            self.number
        )
    }

    /// Looks up a code of the command by its number.
    pub fn of(number: u16) -> Option<Code> {
        ALL.iter().copied().find(|c| c.number == number)
    }
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GIONG-E{:04}", self.number)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_in_range_sorted_and_unique() {
        for pair in ALL.windows(2) {
            assert!(pair[0].number < pair[1].number, "{} {}", pair[0], pair[1]);
        }
        for c in ALL {
            assert!((5000..=5099).contains(&c.number), "{c}");
            assert!(!c.name.is_empty() && !c.summary.is_empty());
            assert!(!c.summary.ends_with('.'), "{c}");
        }
        assert_eq!(Code::USAGE.to_string(), "GIONG-E5000");
        assert_eq!(Code::of(5000), Some(Code::USAGE));
        assert!(Code::USAGE.url().ends_with("/docs/errors/E5000.md"));
    }

    #[test]
    fn every_code_has_its_page_and_every_page_its_code() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/errors");
        if !dir.exists() {
            return; // the published crate has no docs/
        }
        let index = std::fs::read_to_string(dir.join("README.md")).unwrap();
        for c in ALL {
            let file = format!("E{:04}.md", c.number);
            let page = std::fs::read_to_string(dir.join(&file))
                .unwrap_or_else(|e| panic!("{c} has no page docs/errors/{file}: {e}"));
            let title = format!("# {c}: {}", c.summary);
            assert_eq!(page.lines().next(), Some(title.as_str()), "{file}");
            let row = format!("| [{c}]({file}) | `{}` | {} |", c.name, c.summary);
            assert!(index.contains(&row), "docs/errors/README.md lacks {row}");
        }
        for entry in std::fs::read_dir(&dir).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            if let Some(n) = name.strip_prefix("E50").and_then(|r| r.strip_suffix(".md")) {
                let number: u16 = 5000 + n.parse::<u16>().unwrap();
                assert!(
                    Code::of(number).is_some(),
                    "docs/errors/{name} belongs to no code"
                );
            }
        }
    }
}
