//! Which variables and settings may hold a secret: what a build's programs do
//! not get, and what giong puts on no command line.

/// What the words end in that make a variable's name secret, wherever between
/// `_`: `PGPASSWORD`, and `_authToken` of npm.
const SECRET_ENDS: &[&str] = &[
    "TOKEN",
    "TOKENS",
    "SECRET",
    "SECRETS",
    "PASSWORD",
    "PASSWORDS",
    "PASSWD",
    "PASSPHRASE",
    "CREDENTIAL",
    "CREDENTIALS",
    "APIKEY",
    "PRIVATEKEY",
    "SECRETKEY",
    "ACCESSKEY",
];

/// Whole words that do.
const SECRET_WORDS: &[&str] = &[
    "PASS", "PWDS", "COOKIE", "PAT", "DSN", "AUTH", "BEARER", "JWT", "SSHPASS",
];

/// Words before `KEY` that make it a secret one.
const KEY_WORDS: &[&str] = &[
    "API",
    "PRIVATE",
    "SECRET",
    "ACCESS",
    "SIGNING",
    "ENCRYPTION",
    "SSH",
    "GPG",
    "DEPLOY",
    "MASTER",
    "LICENSE",
    "ADMIN",
    "SERVICE",
    "ACCOUNT",
];

/// What cargo sets for the crate it builds: names and features of crates,
/// which may well be called `token`.
const CARGOS: &[&str] = &[
    "CARGO_PKG_",
    "CARGO_FEATURE_",
    "CARGO_CFG_",
    "CARGO_BIN_",
    "CARGO_MANIFEST_",
    "CARGO_CRATE_",
    "DEP_",
];

/// How well-known kinds of token begin.
const TOKENS: &[&str] = &[
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "sk-",
    "sk_live_",
    "sk_test_",
    "rk_live_",
    "sb_secret_",
    "xoxb-",
    "xoxp-",
    "AKIA",
    "ASIA",
    "npm_",
    "eyJ",
    "AGE-SECRET-KEY-",
    "hvs.",
    "pypi-",
    "dckr_pat_",
    "hf_",
    "AIza",
];

/// The ends of names (`dbPassword`) whose value inside a longer one is a
/// secret: in a connection string, on a command line, in a document. In small
/// letters.
const NAMED: &[&str] = &[
    "password",
    "passwd",
    "accountkey",
    "sharedaccesskey",
    "sharedaccesssignature",
    "secret_access_key",
    "secretaccesskey",
];

/// The words whose value is one when it looks like one.
const NAMED_TOKENS: &[&str] = &["token", "secret", "apikey", "api_key", "api-key"];

/// How an `Authorization` header goes on before the secret, where that may be
/// words of a text.
const SCHEMES: &[&str] = &["basic", "bearer", "token", "apikey", "digest", "negotiate"];

/// Whether a variable may hold a secret, by its name, or by a value that is
/// a URL with a password, has a well-known token in it, or says so.
pub fn is_secret(name: &str, value: &str) -> bool {
    if CARGOS.iter().any(|p| name.starts_with(p)) {
        return false;
    }
    let upper = name.to_ascii_uppercase();
    // A proxy is also taken without `http://` before it.
    let proxy = upper.ends_with("_PROXY") && value.contains('@');
    let words = words(&upper);
    // `MYSQL_PWD`, but not `PWD` nor another directory (`PROJECT_PWD`).
    let pwd = words.iter().filter(|w| !w.is_empty()).count() > 1
        && words.contains(&"PWD")
        && !is_directory(value);
    // Of sops, Azure, Datadog and Laravel. An `APP_KEY` may also be the name of
    // something.
    let key = |w: &[&str]| w[1] == "KEY" && ["AGE", "STORAGE", "APP"].contains(&w[0]);
    let of_a_tool = words.windows(2).position(key).is_some_and(|at| {
        let is_whole = at > 0 && at + 2 == words.len();
        is_whole || value.starts_with("base64:") || is_random(value, 16)
    });
    // Of the password managers `bw` and `op`.
    let session = upper == "BW_SESSION" || upper.starts_with("OP_SESSION_");
    has_secret_words(name)
        || proxy
        || pwd
        || of_a_tool
        || session
        || has_password(value)
        || value.contains("-----BEGIN")
        || has_a_token(value)
        || says_one(value)
}

fn words(name: &str) -> Vec<&str> {
    name.split(|c: char| !c.is_ascii_alphanumeric()).collect()
}

fn is_directory(value: &str) -> bool {
    value.starts_with('/') && std::path::Path::new(value).is_dir()
}

/// What is given for a name in a longer value.
struct Given<'a> {
    text: &'a str,
    quoted: bool,
}

/// Whether a longer value names a secret and gives it. A password may begin
/// with anything, so it is one unless it surely is none ([`Given::is_none`]).
fn says_one(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    // Where each `name` is, and what is given for it.
    let each = |name: &'static str| {
        let all = lower.match_indices(name);
        all.filter_map(move |(at, _)| Some((at, Given::after(&value[at + name.len()..])?)))
            .filter(|(at, given)| !given.is_none(&value[..*at]))
    };
    let is_word = |at: usize| {
        !value[..at].ends_with(|c: char| c.is_ascii_alphanumeric())
            || value[at..].starts_with(|c: char| c.is_ascii_uppercase())
    };
    let is_asked = |at: usize| {
        let name = |c: char| c.is_ascii_alphanumeric() || "_-".contains(c);
        value[..at].trim_end_matches(name).ends_with(['?', '&'])
    };
    NAMED.iter().any(|n| each(n).next().is_some())
        || NAMED_TOKENS.iter().any(|n| {
            each(n).any(|(at, given)| {
                let is_one = is_asked(at) || (is_word(at) && is_random(given.first(), 16));
                is_one && !given.text.starts_with('/')
            })
        })
        || each("pwd").any(|(at, given)| {
            let here = ["$PWD", "${PWD", "$(pwd", "`pwd"];
            let is_here = |h: &&str| match given.text.strip_prefix(*h) {
                Some(on) => !on.starts_with(|c: char| c.is_ascii_alphanumeric()),
                None => false,
            };
            let is_here = |text: &str| text == "." || here.iter().any(is_here);
            is_word(at) && !lower[..at].ends_with("old") && !is_here(given.text)
        })
        || each("sig").any(|(at, _)| {
            let before = &lower[..at];
            before.ends_with(['?', '&']) || before.ends_with("sharedaccesssignature ")
        })
        || each("authorization").any(|(_, given)| !given.is_prose())
        || lower.match_indices("password").any(|(at, name)| {
            // `--password x`
            let before = &value[..at];
            let on = value[at + name.len()..].strip_prefix(' ');
            on.is_some_and(|on| !on.is_empty() && !on.starts_with('-')) && is_flag(before, "-")
        })
}

/// Whether `before` ends in a flag that begins with `-` and `begins`, as far as
/// it is there.
fn is_flag(before: &str, begins: &str) -> bool {
    let name = |c: char| c.is_ascii_alphanumeric() || "_-".contains(c);
    let flag = &before[before.trim_end_matches(name).len()..];
    let flag = flag.strip_prefix('-');
    flag.is_some_and(|f| f.starts_with(begins))
}

impl<'a> Given<'a> {
    /// What is given for a name that `rest` follows: `=x`, `="x"`, `": "x"`,
    /// `"=>"x"`. As much of it as tells what it is.
    fn after(rest: &'a str) -> Option<Given<'a>> {
        let end = rest.char_indices().nth(300);
        let rest = &rest[..end.map_or(rest.len(), |(at, _)| at)];
        let quote = |c: char| c == '"' || c == '\'';
        let slash = |s: &str| s.len() - s.trim_start_matches('\\').len();
        let on = rest.trim_start_matches(|c: char| quote(c) || c == '\\');
        // CMake's `-DWITH_PASSWORD:BOOL=ON`.
        let on = on.strip_prefix(":BOOL").unwrap_or(on).trim_start();
        if on.starts_with(":/") {
            // The next one in a list of directories.
            return None;
        }
        let (colon, on) = match on.strip_prefix("=>").or(on.strip_prefix('=')) {
            Some(on) => (false, on),
            None => (true, on.strip_prefix(':')?),
        };
        let from = on.trim_start_matches([' ', '\t']);
        let quoted = |text| Some(Given { text, quoted: true });
        let opens = &from[slash(from)..];
        let Some(q) = opens.chars().next().filter(|c| quote(*c)) else {
            let ends = |c: char| match colon {
                true => "\r\n,}".contains(c),
                false => c.is_whitespace(),
            };
            let text = from.split(ends).next().unwrap_or("");
            return Some(Given {
                text,
                quoted: false,
            });
        };
        let inside = &opens[1..];
        let next = &inside[slash(inside)..];
        let upto = |text: &'a str, q: char| text.split(q).next().unwrap_or("");
        match next.chars().next() {
            // Closed at once.
            Some(c) if c == q && slash(inside) == slash(from) => {
                // `""x"` begins with a quote, doubled.
                let shell = |c: char| (quote(c) || c == '\\') && (c != q || slash(from) > 0);
                let ends = |c: char| c.is_whitespace() || ",;&)]}".contains(c) || shell(c);
                quoted(match next[1..].chars().next() {
                    Some(c) if !ends(c) => &next[1..],
                    _ => "",
                })
            }
            // A string in a string: `"\"x\""`.
            Some(c) if quote(c) => {
                let text = upto(&next[1..], c);
                let on = next[1 + text.len()..].strip_prefix(c).unwrap_or("");
                let on = on.trim_start_matches('\\');
                let empty = text.trim_end_matches('\\').is_empty();
                // `"\"\"x"` begins with two quotes.
                quoted(match empty && !on.starts_with(q) {
                    true => next,
                    false => text.trim_end_matches('\\'),
                })
            }
            _ if slash(from) > 0 => quoted(upto(inside, q).trim_end_matches('\\')),
            _ => quoted(upto(inside, q)),
        }
    }

    /// Whether it is no secret, whatever the name that ends `before`: nothing,
    /// a file or directory that is there, `null` and the like, or, for a macro
    /// or a setting of a C compiler or of CMake (`-DRESET_PASSWORD=1`), a
    /// switch or a number.
    fn is_none(&self, before: &str) -> bool {
        let text = self.text;
        let of = |words: &[&str], text: &str| words.iter().any(|w| text.eq_ignore_ascii_case(w));
        let is_path = text.starts_with('/') && text.contains(|c: char| c.is_ascii_alphanumeric());
        let nothing = ["null", "true", "false", "none"];
        let switch = ["on", "off", "yes", "no", "auto", "true", "false"];
        let macros = |text: &str| {
            let number = text.len() <= 5 && text.bytes().all(|b| b.is_ascii_digit());
            (number || of(&switch, text)) && is_flag(before, "D")
        };
        text.is_empty()
            || (is_path && std::path::Path::new(text).exists())
            || match self.quoted {
                true => macros(text),
                false => {
                    of(&nothing, text.trim_end_matches([')', ']', '}', ',']))
                        || macros(text.split(',').next().unwrap_or(""))
                }
            }
    }

    /// Its first word.
    fn first(&self) -> &str {
        let ends = |c: char| c.is_whitespace() || "\"'&;,".contains(c);
        self.text.split(ends).next().unwrap_or("")
    }

    /// Whether it goes on like a text that people read ("send the
    /// Authorization: header again") and not like a header.
    fn is_prose(&self) -> bool {
        let is_word = |w: &str| w.bytes().all(|b| b.is_ascii_lowercase());
        !SCHEMES.contains(&self.text.split_whitespace().next().unwrap_or(""))
            && self.text.split_whitespace().take(2).all(is_word)
    }
}

/// Whether a file of settings (cargo's) may hold a secret: something in it is
/// called one, or looks like one as a variable's value does.
///
/// Any character may stand in a password, those of TOML among them, so it is
/// not looked for piece by piece: one is there where a `:` and later an `@` are
/// on a line, but for the name before a host in `ssh://git@host`. What could
/// hide either of them counts as well. Each piece may be the name of a variable
/// under `[env]` (`env.BW_SESSION` too), or a value.
#[cfg(target_os = "linux")]
pub fn holds_a_secret(settings: &str) -> bool {
    let mut pieces = settings.split(|c: char| c.is_whitespace() || "\"',[]{}=".contains(c));
    let password = |line: &str| {
        let before = line.rsplit_once('@').map(|(before, _)| before);
        before.is_some_and(|b| b.replace("ssh://", "").contains(':'))
    };
    // With a value that makes a secret of each name that may be one.
    let named = |p: &str| {
        let is_name = p
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b));
        is_name && is_secret(p.rsplit('.').next().unwrap_or(p), "base64:")
    };
    let any = |of: &[&str]| of.iter().any(|x| settings.contains(x));
    has_secret_words(settings)
        || pieces.any(|p| named(p) || is_secret("", p))
        || says_one(settings)
        || settings.lines().any(password)
        || any(&["\\u", "\\U", "\\x"])
        || (any(&["\"\"\"", "'''"]) && any(&["@"]))
}

fn has_secret_words(text: &str) -> bool {
    let upper = text.to_ascii_uppercase();
    let words = words(&upper);
    words
        .iter()
        .any(|w| SECRET_WORDS.contains(w) || SECRET_ENDS.iter().any(|e| w.ends_with(e)))
        || words
            .windows(2)
            .any(|w| w[1] == "KEY" && KEY_WORDS.contains(&w[0]))
        || words
            .windows(2)
            .any(|w| w[1] == "KEY" && w[0] == "ID" && upper.contains("ACCESS"))
}

/// Nothing that a person thought up, but a token, of `least` characters.
fn is_random(s: &str, least: usize) -> bool {
    s.len() >= least && s.contains(|c: char| c.is_ascii_digit()) && !s.contains(char::is_whitespace)
}

/// A URL with a password in it, or a token in the user's place.
fn has_password(value: &str) -> bool {
    value.match_indices("://").any(|(at, mark)| {
        // `ssh://org-1234@host` is a name.
        let name = value[..at].ends_with("ssh");
        let rest = value[at + mark.len()..].split(['/', '?', '#']).next();
        rest.and_then(|authority| authority.rsplit_once('@'))
            .is_some_and(|(user, _)| user.contains(':') || (!name && is_random(user, 20)))
    })
}

/// A well-known kind of token: all of the value, or somewhere in it, where
/// it is not a part of a name or of a path.
fn has_a_token(value: &str) -> bool {
    TOKENS.iter().any(|token| {
        // A JWT is in three parts, and Amazon's are of letters and digits.
        let amazons = *token == "AKIA" || *token == "ASIA";
        let is_part = |c: char| {
            c.is_ascii_alphanumeric()
                || (!amazons && (c == '_' || c == '-'))
                || (*token == "eyJ" && c == '.')
        };
        let begins = |at: usize| {
            let before = value[..at].chars().next_back();
            !before.is_some_and(|c| c.is_ascii_alphanumeric() || "_-./".contains(c))
        };
        let starts = value.match_indices(token).filter(|(at, _)| begins(*at));
        // The first few are enough: a value of nothing else is no variable.
        let mut starts = starts
            .take(16)
            .map(|(at, _)| (at, &value[at + token.len()..]));
        starts.any(|(at, on)| {
            let on = &on[..on.find(|c| !is_part(c)).unwrap_or(on.len())];
            // Hugging Face's have no digit.
            let mixed = |on: &str| {
                on.contains(|c: char| c.is_ascii_uppercase())
                    && on.contains(|c: char| c.is_ascii_lowercase())
            };
            is_random(on, 20)
                || (on.len() >= 30 && mixed(on))
                || (on.len() >= 16 && (at == 0 || amazons))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_told_from_what_cargo_sets() {
        for (name, value) in [
            ("GITHUB_TOKEN", "x"),
            ("CARGO_REGISTRY_TOKEN", "x"),
            ("CARGO_REGISTRIES_MINE_TOKEN", "x"),
            ("AWS_SECRET_ACCESS_KEY", "x"),
            ("AWS_ACCESS_KEY_ID", "x"),
            ("STRIPE_API_KEY", "x"),
            ("db_password", "x"),
            ("PGPASSWORD", "x"),
            ("MYSQL_PWD", "x"),
            ("npm_config_//registry.npmjs.org/:_authToken", "x"),
            ("INPUT_NPM-TOKEN", "x"),
            ("spring.datasource.password", "x"),
            ("DATABASE_URL", "postgres://u:p@localhost/x"),
            ("HTTPS_PROXY", "http://u:p@proxy:3128"),
            ("https_proxy", "u:p@proxy:3128"),
            ("WHATEVER", "ghp_0123456789abcdef"),
            ("BUNDLE_X__COM", "u:ghp_0123456789abcdef0123"),
            ("GIT_CONFIG_VALUE_0", "AUTHORIZATION: basic eA=="),
            ("DB_PWD_PROD", "x"),
            ("FEEDS", r#"[{"username":"u","password":"x"}]"#),
            ("DATABASE_URL", "postgresql://h/db?user=u&password=x"),
            ("STORAGE", "AccountName=x;AccountKey=eA==;"),
            ("DB", "Server=h;Uid=u;Pwd=x;"),
            ("INDEXES", "https://a.example/x https://u:p@b.example/x"),
            ("REMOTE", "https://0123456789abcdefabcd@git.example/x"),
            ("PAID", "sk_live_0123456789abcdef"),
            ("KEYS", "a AKIA0123456789ABCDEF b"),
            ("JWTS", "x=eyJhbGciOiJIUzI1NiJ9.eyJ9.0123"),
            ("SOPS_AGE_KEY", "x"),
            ("AZURE_STORAGE_KEY", "x"),
            ("DD_APP_KEY", "x"),
            ("MY_PRIVATEKEY", "x"),
            ("SSHPASS", "x"),
            ("BW_SESSION", "x"),
            ("OP_SESSION_me", "x"),
            ("INPUT_DB-PWD", "x"),
            ("spring.datasource.pwd", "x"),
            ("APP_KEY", "base64:2fl+Ktvkflx="),
            ("AZURE_STORAGE_KEY_1", "Eby8vdM02xNOcqFlqUwJ/K1SZFPTOtr/=="),
            (
                "JAVA_TOOL_OPTIONS",
                "-Da=b -Djavax.net.ssl.trustStorePassword=x",
            ),
            ("ARGS", "-u root --password=hunter2"),
            ("RUN", "PGPASSWORD=x psql"),
            ("RUN", "MYSQL_PWD=x mysql"),
            ("DOCKER", "-e POSTGRES_PASSWORD='x y'"),
            ("DOC", r#"{"db_password" : "x"}"#),
            ("DOC", r#"{\"dbPassword\":\"x\"}"#),
            ("DOC", r#"{"password"=>"1x"}"#),
            ("DOC", "password: hunter2"),
            ("HOOK", "https://hooks.example/x?token=abcdef"),
            ("HOOK", "https://hooks.example/x?a=b&access_token=abcdef"),
            ("BLOB", "https://x.example/c?sv=2024-11-04&sig=abc%3D"),
            ("RC", "//npm.example/:_authToken=0123456789abcdef"),
            ("RC", "client_secret: 0123456789abcdef"),
            ("AWS", "aws_secret_access_key=wJalrXUtnFEMI/K7MDENG/x"),
            ("DOCKER", "login -u u --password hunter2"),
            // Shorter than a real one: GitHub takes no push with a token in it.
            ("HUB", "x hf_AbCdEfGhIjKlMnOpQrStUvWxYzAbCd y"),
            ("QUEUE", "nats://s3cr3tT0ken0123456789@nats.example:4222"),
            ("HEADER", "Authorization: token 0123456789abcdef"),
            ("HEADER", "Authorization:Basic eA=="),
            ("DOTENV", "DB_PASSWORD=\nDB_PWD=x\nDB_HOST=x"),
            ("HEADER", r#"{"Proxy-Authorization": "Digest x"}"#),
            (
                "HEADER",
                "Authorization: Splunk 01234567-89ab-cdef-0123-456789abcdef",
            ),
            ("HEADER", "Authorization: Bot MTk4NjIyNDgzNDcxOTI1MjQ4"),
            ("HEADER", "-H 'Authorization: Key x'"),
            (
                "DOC",
                r#"{"username":"admin","password":"on a dark desert highway"}"#,
            ),
            ("DOC", r#"{"password":"true"}"#),
            ("PIN", "Uid=app;Pwd=123;"),
            ("DB", "Server=h;Password=;a=u"),
            ("PIN", "https://h.example/?user=u&password=123"),
            ("JAVA", "-Dhttp.proxyPassword=12345"),
            ("CFLAGS", r#"-DWIFI_PASSWORD="\"hunter2-and-more\"" -Os"#),
            ("CFLAGS", "-DWIFI_PASSWORD=\\\"1 2 3\\\""),
            ("HEADER", "SharedAccessSignature sr=x&sig=abc&se=1"),
            ("HEADER", "SharedAccessSignature sig=abc&se=1&sr=x"),
            ("DB_PWD", "/x+0"),
            ("TLS", "-----BEGIN PRIVATE KEY-----"),
        ] {
            assert!(is_secret(name, value), "{name}={value}");
        }
        for (name, value) in [
            ("PATH", "/usr/bin"),
            ("CARGO_FEATURE_TOKEN", "1"),
            ("CARGO_PKG_NAME", "secret"),
            ("DEP_Z_AUTH", "x"),
            ("DATABASE_URL", "sqlite://data.db"),
            ("HTTPS_PROXY", "http://proxy:3128"),
            ("KEYBOARD", "us"),
            ("OPT_LEVEL", "3"),
            ("PASSTHROUGH", "1"),
            ("PWD", "/home/u/app"),
            ("PROJECT_PWD", "/usr"),
            ("OLDPWD", "/home/u"),
            ("DESKTOP_SESSION", "gnome"),
            ("REMOTE", "ssh://org-1234567890123456@github.com/x"),
            (
                "RUSTFLAGS",
                r#"--cfg feature="password" -Ctarget-cpu=native"#,
            ),
            ("CFLAGS", "-O2 -DRESET_PASSWORD=1 -DPASSWORD=\"\" -DX"),
            (
                "CFLAGS",
                "-DPASSWORD=\\\"\\\" -DMAX_PASSWORD=128 -DHAS_PASSWD=true",
            ),
            (
                "CFLAGS",
                "-DTOKEN=4 -DSECRET=struct_of_secrets_t -DPASSWORD_MAX=64",
            ),
            (
                "CFLAGS",
                "-D_PATH_PASSWD=\\\"/etc/passwd\\\" -Wp,-DRESET_PASSWORD=1,-DX=2",
            ),
            ("CFLAGS", "-DPASSWORD=\"\\\"\\\"\" -DMAX_PASSWORD=1024"),
            (
                "CONFIGURE",
                "--with-passwd=/etc/passwd --with-libsecret=/opt/libsecret-0.21.4",
            ),
            (
                "CMAKE_ARGS",
                "-DWITH_PASSWORD:BOOL=ON -DWITH_PASSWORD=auto -DLIBSECRET=/x/y-0.21.4z",
            ),
            (
                "RUSTFLAGS",
                "--remap-path-prefix=/home/u/jsonwebtoken=/build/jsonwebtoken-9.3.0",
            ),
            ("DOC", r#"{"password":null,"token":"","secret":false}"#),
            ("DOC", r#"{"password":"","token":''}"#),
            ("ASK", "mysql --password -u root"),
            ("LIBS", "/opt/password:/opt/token:/usr/lib"),
            ("MAKEFLAGS", " -- PWD=/usr OLDPWD=/srv/gone"),
            ("MAKEFLAGS", " -- PWD=."),
            ("RUNNER", "env PWD=$PWD qemu"),
            ("REGIONS", "EU_WEST,ASIA_PACIFIC_SOUTHEAST"),
            ("APP_KEY", "x"),
            ("DESIGN", "a=1&design=2 sig=3"),
            ("DOTENV", "DB_PASSWORD=\nDB_PWD=\r\nDB_HOST=x"),
            ("MESSAGE", "send the Authorization: header again"),
            ("LIBS", "/srv/SharedAccess/lib:/srv/x?token=/y"),
            ("BRANCH", "hf_import-2024-1"),
            ("CARGO_TARGET_DIR", "hf_build-output-2"),
            ("STORAGE_KEY", "local"),
            ("APP_KEY_PREFIX", "x"),
            ("MAIL", "write to https://a.example or a.person@b.example"),
            ("CACHE", "/var/cache/hf_hub-0.32.4-x86_64-linux"),
            ("WHERE", "/opt/sk-learn-1.2.3-cp310-manylinux"),
            ("NOTE", "uses npm_config_registry_of_ours"),
        ] {
            assert!(!is_secret(name, value), "{name}={value}");
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn cargos_settings_are_told_from_those_with_a_secret() {
        for settings in [
            "",
            "[build]\njobs = 4\nrustflags = [\"-C\", \"link-arg=-fuse-ld=mold\"]\n",
            "[target.x86_64-unknown-linux-gnu]\nlinker = \"clang\"\n",
            "[source.mirror]\nregistry = \"sparse+https://mirror.example/index/\"\n",
            "[registries.ours]\nindex = \"ssh://git@git.example/index.git\"\n",
            "[net]\ngit-fetch-with-cli = true\n[alias]\nxt = \"run -p xtask --\"\n",
            "# relative to the $PWD of cargo, not to that of the pwd\n[build]\njobs = 4\n",
            "# with PWD=\n[target.x]\nrunner = \"env PWD=/tmp qemu\"\n",
            "# from $PWD/target\n[target.x]\nrunner = \"docker run -v $PWD:/app -w /app x\"\n",
            "# ask ops@example.org\n[build]\nrustflags = \"-Clink-arg=@/etc/args\"\n",
        ] {
            assert!(!holds_a_secret(settings), "{settings}");
        }
        for settings in [
            "[registry]\ntoken = \"x\"\n",
            "[registries.ours]\nindex = \"https://u:p@git.example/index.git\"\n",
            "[http]\nproxy = \"u:p@proxy:3128\"\n",
            "[env]\nDEPLOY_KEY = \"x\"\n",
            "[env]\nMYSQL_PWD = \"x\"\n",
            "env = { DB_PWD_PROD = \"x\" }\n",
            "[env]\nBW_SESSION = \"x\"\n",
            "[env.BW_SESSION]\nvalue = \"x\"\n",
            "env.OP_SESSION_me = \"x\"\n",
            "[env]\nAPP_KEY = \"base64:2fl+Ktvkflx=\"\n",
            "[env]\nX = \"Authorization: Splunk 01234567-89ab-cdef-0123-456789abcdef\"\n",
            "[env]\nSAS = \"SharedAccessSignature sr=x&sig=abc&se=1\"\n",
            "[env]\nSOPS_AGE_KEY = \"x\"\n",
            "[env]\nDB = \"Server=h;Uid=u;Pwd=x;\"\n",
            "[env]\nSTORAGE = \"AccountName=x;AccountKey=eA==\"\n",
            "[env]\nWHATEVER = \"ghp_0123456789abcdef\"\n",
            "[registry]\nglobal-credential-providers = [\"cargo:token\"]\n",
            "[http]\nproxy = \"http://user:hun\\u0040ter2\\u0040proxy\"\n",
            "[http]\nproxy = \"\"\"http://user:hun\\\n  ter2@proxy\"\"\"\n",
            "[registries.ours]\nindex = \"ssh://git:p@git.example/index.git\"\n",
        ] {
            assert!(holds_a_secret(settings), "{settings}");
        }
        // Whatever is in the password, in a string of either sort.
        for c in "=,[]{}'\"# /?@:;\\%&+~".chars() {
            for scheme in ["", "http://"] {
                let url = format!("{scheme}user:hun{c}ter2@proxy:3128");
                let basic = url.replace('\\', r"\\").replace('"', "\\\"");
                for value in [format!("\"{basic}\""), format!("'{url}'")] {
                    let settings = format!("[http]\nproxy = {value}\n");
                    assert!(holds_a_secret(&settings), "{settings}");
                }
            }
        }
    }

    /// Whatever a password begins with.
    #[test]
    fn a_password_in_a_longer_value_may_begin_with_anything() {
        let printable = || (' '..='~').chain(['é', 'ế']);
        for (a, b) in printable().flat_map(|a| printable().map(move |b| (a, b))) {
            let password = format!("{a}{b}kd9");
            let escaped = |q: char| {
                let text = password.replace('\\', r"\\");
                text.replace(q, &format!("\\{q}"))
            };
            let mut values = vec![
                format!(
                    r#"{{"username":"u","password":"{}","port":1}}"#,
                    escaped('"')
                ),
                format!("host=h password='{}' user=u", escaped('\'')),
                format!(
                    "Uid=u;Password=\"{}\";Server=h",
                    password.replace('"', "\"\"")
                ),
            ];
            if !password.contains([' ', '\'', '"', '\\', ';']) {
                values.push(format!("host=h password={password} user=u"));
                values.push(format!("Uid=u;Pwd={password};Server=h"));
                values.push(format!("-u root --password={password}"));
            }
            for value in values {
                assert!(is_secret("X", &value), "{value}");
            }
        }
    }

    /// A long value costs no more than its length: eight times the length is
    /// eight times the time, and not sixty-four. What the machine does besides
    /// makes a run longer and never shorter, so the best of each counts, and of
    /// that only the CPU time: with four programs to a CPU no run of 3 ms is
    /// left alone.
    #[test]
    fn a_value_of_beginnings_is_read_once() {
        let time = |some: &str, length: usize| {
            let value = format!("x {}", some.repeat(length / some.len()));
            let begins = crate::unixproc::cpu_time();
            assert!(!is_secret("X", &value), "{some}");
            crate::unixproc::cpu_time() - begins
        };
        for some in [
            "sk-",
            " sk-",
            " eyJ",
            "://",
            " password= \n",
            "password\":null,",
            "password=\"\" ",
            "password='\"\"' ",
            "-Dpassword=1,",
            "password ",
            "secret=aaaa",
            "pwd=. ",
            "password",
            "password\"",
            "token=/",
            "pwd=$PWD ",
            "authorization: a text\n",
            "?sig ",
        ] {
            let mut best = (std::time::Duration::MAX, std::time::Duration::MAX);
            for run in 0..20 {
                best = (
                    best.0.min(time(some, 8_000)),
                    best.1.min(time(some, 64_000)),
                );
                if run >= 2 && best.1 < best.0 * 32 {
                    break;
                }
            }
            assert!(best.1 < best.0 * 32, "{some}: {best:?}");
        }
    }
}
