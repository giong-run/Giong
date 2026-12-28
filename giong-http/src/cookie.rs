//! Cookies (RFC 6265): the ones a request carries, and the `Set-Cookie`
//! field that asks a browser to keep one.

use std::borrow::Cow;
use std::fmt::{self, Write};
use std::time::Duration;

use giong::error::{Code, Error};

use crate::parse::is_token_str;
use crate::{Request, Response};

/// The longest name and value together, and the longest path or domain, that
/// browsers keep (RFC 6265bis, section 5.6). They drop a longer cookie
/// without a word.
const MAX_PAIR: usize = 4096;
const MAX_ATTRIBUTE: usize = 1024;

/// When a browser sends a cookie along with a request that another site
/// caused ([`SetCookie::same_site`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SameSite {
    /// Never: not even when a user follows a link from another site, who
    /// then arrives signed out.
    Strict,
    /// Only when the user goes to the page (follows a link): the default,
    /// which keeps forms and scripts of other sites from acting for the user.
    Lax,
    /// Always, for a page embedded in other sites. Needs `Secure`.
    None,
}

/// A cookie for the browser to keep, sent with [`Response::cookie`].
///
/// What is not said is what a session cookie should be: scripts cannot read
/// it (`HttpOnly`), it travels over HTTPS only (`Secure`), other sites cannot
/// use it (`SameSite=Lax`), it holds for the whole site (`Path=/`) and for
/// this host alone, and it goes when the browser closes.
///
/// ```
/// use std::time::Duration;
/// use giong_http::{Response, SetCookie};
///
/// let session = SetCookie::new("session", "dGhlIHNhbXBsZQ")
///     .max_age(Duration::from_secs(7 * 24 * 3600));
/// let response = Response::redirect(303, "/").cookie(session);
/// assert_eq!(
///     response.get_header("set-cookie"),
///     Some("session=dGhlIHNhbXBsZQ; Path=/; Max-Age=604800; HttpOnly; Secure; SameSite=Lax"),
/// );
/// ```
///
/// Browsers take `Secure` cookies from `http://localhost` too, except
/// Safari: there, and for a service without HTTPS, turn it off with
/// [`secure`](Self::secure).
///
/// The value is sent as it is. Whoever has the browser can read and change
/// it: put a random session id in it, or sign what it holds.
#[derive(Debug, Clone)]
pub struct SetCookie {
    name: Cow<'static, str>,
    value: Cow<'static, str>,
    path: Cow<'static, str>,
    domain: Option<Cow<'static, str>>,
    max_age: Option<Duration>,
    http_only: bool,
    secure: bool,
    same_site: SameSite,
}

impl SetCookie {
    /// The cookie `name` with `value`.
    ///
    /// # Panics
    ///
    /// Panics where [`try_new`](Self::try_new) is an error: use that one for
    /// a value from outside the program.
    #[track_caller]
    pub fn new(name: impl Into<Cow<'static, str>>, value: impl Into<Cow<'static, str>>) -> Self {
        match Self::try_new(name, value) {
            Ok(cookie) => cookie,
            Err(e) => panic!("{e}"),
        }
    }

    /// Like [`new`](Self::new), but a name or value that no cookie can have
    /// is an error instead of a panic.
    ///
    /// ```
    /// use giong_http::SetCookie;
    ///
    /// assert!(SetCookie::try_new("theme", "dark").is_ok());
    /// assert!(SetCookie::try_new("theme", "dark; Domain=example.com").is_err());
    /// ```
    ///
    /// # Errors
    ///
    /// An error with the code `GIONG-E1119`
    /// ([`Code::HttpInvalidResponse`])
    /// if `name` is not a token, if `value` has a space, a `"`, `,`, `;` or
    /// `\`, a control character or one that is not ASCII, or if the two are
    /// longer than the 4,096 bytes browsers keep. The message does not repeat
    /// the value.
    pub fn try_new(
        name: impl Into<Cow<'static, str>>,
        value: impl Into<Cow<'static, str>>,
    ) -> Result<Self, Error> {
        let (name, value) = (name.into(), value.into());
        if !is_token_str(name.as_bytes()) {
            return Err(invalid(
                format!("{name:?} is not a valid cookie name"),
                "a cookie's name is letters, digits and !#$%&'*+-.^_`|~",
            ));
        }
        if let Some(at) = value.bytes().position(|b| !is_cookie_octet(b)) {
            return Err(invalid(
                format!(
                    "the value of the cookie {name} has the byte {:#04x} at {at}, which a cookie \
                     cannot hold",
                    value.as_bytes()[at]
                ),
                "encode the value, in base64url or hexadecimal say: a cookie holds visible \
                 ASCII without a space, `\"`, `,`, `;` or `\\`",
            ));
        }
        let len = name.len() + value.len();
        if len > MAX_PAIR {
            return Err(invalid(
                format!("the cookie {name} has {len} bytes, and browsers keep {MAX_PAIR}"),
                "keep the data on the server and send its id",
            ));
        }
        Ok(Self {
            name,
            value,
            path: Cow::Borrowed("/"),
            domain: None,
            max_age: None,
            http_only: true,
            secure: true,
            same_site: SameSite::Lax,
        })
    }

    /// Makes the browser forget the cookie `name`: an empty value that has
    /// expired already.
    ///
    /// The browser takes it for the same cookie only with the
    /// [`path`](Self::path) and [`domain`](Self::domain) it was set with.
    ///
    /// # Panics
    ///
    /// Panics if `name` is not a token, as [`new`](Self::new) does.
    #[track_caller]
    pub fn removal(name: impl Into<Cow<'static, str>>) -> Self {
        Self::new(name, "").max_age(Duration::ZERO)
    }

    /// How long the browser keeps the cookie, in whole seconds. Not set, it
    /// goes when the browser closes. Browsers cut it to 400 days.
    pub fn max_age(mut self, age: Duration) -> Self {
        self.max_age = Some(age);
        self
    }

    /// Sends the cookie only for paths under `path` (default `/`, all).
    ///
    /// This is no protection: a page at any path of the host can get at it.
    ///
    /// # Panics
    ///
    /// Panics if `path` does not start with `/`, has a `;`, a control
    /// character or one that is not ASCII, or is longer than 1,024 bytes.
    #[track_caller]
    pub fn path(mut self, path: impl Into<Cow<'static, str>>) -> Self {
        let path = path.into();
        assert!(
            path.starts_with('/') && is_attribute(&path),
            "giong-http: invalid path for the cookie {}: {path:?}",
            self.name
        );
        self.path = path;
        self
    }

    /// Sends the cookie to `domain` and every host under it, such as
    /// `example.com` for `app.example.com` and `api.example.com`. Not set,
    /// only this host gets it, which is the safer choice.
    ///
    /// # Panics
    ///
    /// Panics if `domain` is not a host name: letters, digits, `-` and `.`.
    #[track_caller]
    pub fn domain(mut self, domain: impl Into<Cow<'static, str>>) -> Self {
        let domain = domain.into();
        let host = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.');
        assert!(
            !domain.is_empty() && domain.bytes().all(host) && is_attribute(&domain),
            "giong-http: invalid domain for the cookie {}: {domain:?}",
            self.name
        );
        self.domain = Some(domain);
        self
    }

    /// Whether scripts are kept from reading the cookie (default `true`).
    /// Turn it off only for one that JavaScript has to read.
    pub fn http_only(mut self, on: bool) -> Self {
        self.http_only = on;
        self
    }

    /// Whether the cookie travels over HTTPS only (default `true`).
    pub fn secure(mut self, on: bool) -> Self {
        self.secure = on;
        self
    }

    /// When the browser sends the cookie with requests that other sites
    /// cause (default [`SameSite::Lax`]).
    pub fn same_site(mut self, when: SameSite) -> Self {
        self.same_site = when;
        self
    }

    /// Why browsers would drop this cookie without a word, if they would.
    fn dropped_by_browsers(&self) -> Option<&'static str> {
        // Browsers compare the prefixes without regard to case.
        let starts = |prefix: &str| {
            let start = self.name.get(..prefix.len());
            start.is_some_and(|s| s.eq_ignore_ascii_case(prefix))
        };
        if !self.secure {
            if self.same_site == SameSite::None {
                return Some("SameSite=None needs Secure");
            }
            if starts("__Secure-") || starts("__Host-") {
                return Some("a name that starts with __Secure- or __Host- needs Secure");
            }
        }
        if starts("__Host-") && (self.domain.is_some() || self.path != "/") {
            return Some("a name that starts with __Host- needs Path=/ and no Domain");
        }
        None
    }
}

/// The field value of `Set-Cookie`.
impl fmt::Display for SetCookie {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}={}; Path={}", self.name, self.value, self.path)?;
        if let Some(domain) = &self.domain {
            write!(f, "; Domain={domain}")?;
        }
        if let Some(age) = self.max_age {
            write!(f, "; Max-Age={}", age.as_secs())?;
        }
        if self.http_only {
            f.write_str("; HttpOnly")?;
        }
        if self.secure {
            f.write_str("; Secure")?;
        }
        f.write_str(match self.same_site {
            SameSite::Strict => "; SameSite=Strict",
            SameSite::Lax => "; SameSite=Lax",
            SameSite::None => "; SameSite=None",
        })
    }
}

impl Response {
    /// Asks the browser to keep `cookie`. Each call adds one.
    ///
    /// ```
    /// use giong_http::{Response, SetCookie};
    ///
    /// let signed_out = Response::redirect(303, "/").cookie(SetCookie::removal("session"));
    /// # let _ = signed_out;
    /// ```
    ///
    /// # Panics
    ///
    /// Panics if browsers would drop the cookie without a word:
    /// [`SameSite::None`] or a name that starts with `__Secure-` or
    /// `__Host-` without [`secure`](SetCookie::secure), or `__Host-` with a
    /// [`domain`](SetCookie::domain) or a [`path`](SetCookie::path) other
    /// than `/`.
    #[track_caller]
    pub fn cookie(self, cookie: SetCookie) -> Self {
        if let Some(why) = cookie.dropped_by_browsers() {
            panic!(
                "giong-http: browsers would drop the cookie {}: {why}",
                cookie.name
            );
        }
        // Room for the attributes of most.
        let mut value = String::with_capacity(cookie.name.len() + cookie.value.len() + 80);
        let _ = write!(value, "{cookie}");
        self.header("Set-Cookie", value)
    }
}

impl Request {
    /// The value of the cookie `name`, as the client sent it; names are
    /// case-sensitive.
    ///
    /// ```
    /// use giong_http::Request;
    ///
    /// let req = Request::from_bytes(
    ///     b"GET / HTTP/1.1\r\nHost: x\r\nCookie: theme=dark; session=dGhlIHNhbXBsZQ\r\n\r\n",
    /// )
    /// .unwrap();
    /// assert_eq!(req.cookie("session"), Some("dGhlIHNhbXBsZQ"));
    /// assert_eq!(req.cookie("Session"), None);
    /// ```
    ///
    /// Of several cookies with this name, the first: browsers send the one
    /// with the longest path first. A neighbour that may set cookies for the
    /// whole domain (`evil.example.com` for `example.com`) can get in front
    /// that way; browsers refuse to let it for a name that starts with
    /// `__Host-`.
    pub fn cookie(&self, name: &str) -> Option<&str> {
        self.cookies().find(|(n, _)| *n == name).map(|(_, v)| v)
    }

    /// The cookies the client sent, in its order, as name and value. What is
    /// not `name=value` in UTF-8 is left out.
    pub fn cookies(&self) -> impl Iterator<Item = (&str, &str)> {
        self.headers()
            .filter(|(name, _)| name.eq_ignore_ascii_case("cookie"))
            .flat_map(|(_, value)| value.split(|&b| b == b';'))
            .filter_map(|pair| std::str::from_utf8(pair).ok()?.split_once('='))
            .map(|(name, value)| (trim(name), trim(value)))
            .filter(|(name, _)| !name.is_empty())
    }
}

/// Without the spaces and tabs around it.
fn trim(s: &str) -> &str {
    s.trim_matches([' ', '\t'])
}

/// `cookie-octet` (RFC 6265, section 4.1.1).
fn is_cookie_octet(b: u8) -> bool {
    b.is_ascii_graphic() && !matches!(b, b'"' | b',' | b';' | b'\\')
}

/// Whether `value` can be the value of a `Path` or `Domain`.
fn is_attribute(value: &str) -> bool {
    let ok = |b: u8| (b' '..=b'~').contains(&b) && b != b';';
    value.len() <= MAX_ATTRIBUTE && value.bytes().all(ok)
}

fn invalid(message: String, fix: &'static str) -> Error {
    Error::new(Code::HttpInvalidResponse, message, fix)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(cookies: &[&[u8]]) -> Request {
        let mut raw = b"GET / HTTP/1.1\r\nHost: t\r\n".to_vec();
        for line in cookies {
            raw.extend_from_slice(b"Cookie: ");
            raw.extend_from_slice(line);
            raw.extend_from_slice(b"\r\n");
        }
        raw.extend_from_slice(b"\r\n");
        Request::from_bytes(&raw).unwrap()
    }

    #[test]
    fn cookies_are_read_from_every_field() {
        let req = request(&[
            b"a=1; b=x=y;c=;  d = 4 ; a=2",
            b"; =no name; no value; e=caf\xc3\xa9; bad=\xff; f=\"q\"",
        ]);
        let all: Vec<_> = req.cookies().collect();
        assert_eq!(
            all,
            [
                ("a", "1"),
                ("b", "x=y"),
                ("c", ""),
                ("d", "4"),
                ("a", "2"),
                ("e", "café"),
                ("f", "\"q\"")
            ]
        );
        assert_eq!(req.cookie("a"), Some("1"));
        assert_eq!(req.cookie("c"), Some(""));
        assert_eq!(req.cookie("A"), None);
        assert_eq!(req.cookie("bad"), None);
        assert_eq!(request(&[]).cookies().count(), 0);
    }

    #[test]
    fn the_attributes_are_written() {
        let all = SetCookie::new("id", "7")
            .path("/app")
            .domain("example.com")
            .max_age(Duration::from_millis(90_500))
            .http_only(false)
            .same_site(SameSite::None);
        assert_eq!(
            all.to_string(),
            "id=7; Path=/app; Domain=example.com; Max-Age=90; Secure; SameSite=None"
        );
        assert_eq!(
            SetCookie::removal("id")
                .secure(false)
                .same_site(SameSite::Strict)
                .to_string(),
            "id=; Path=/; Max-Age=0; HttpOnly; SameSite=Strict"
        );
    }

    #[test]
    fn each_cookie_is_a_field_of_its_own() {
        let resp = Response::new(204)
            .cookie(SetCookie::new("a", "1"))
            .cookie(SetCookie::new("b", "2"));
        let set: Vec<_> = resp
            .headers()
            .filter(|(n, _)| *n == "Set-Cookie")
            .map(|(_, v)| v.split(';').next().unwrap())
            .collect();
        assert_eq!(set, ["a=1", "b=2"]);
    }

    #[test]
    fn what_a_cookie_cannot_hold_is_an_error() {
        for value in ["a b", "a;b", "a,b", "a\\b", "\"a\"", "a\r\nb", "é", "\0"] {
            let e = SetCookie::try_new("id", value).unwrap_err();
            assert_eq!(e.code(), Code::HttpInvalidResponse, "{value:?}");
            assert!(!e.to_string().contains(value), "{e}");
        }
        for name in ["", "a b", "a=b", "a;", "é"] {
            assert!(SetCookie::try_new(name, "1").is_err(), "{name:?}");
        }
        assert!(SetCookie::try_new("id", "v".repeat(MAX_PAIR - 2)).is_ok());
        assert!(SetCookie::try_new("id", "v".repeat(MAX_PAIR - 1)).is_err());
    }

    /// Whether `Response::cookie` takes it.
    fn kept(cookie: SetCookie) -> bool {
        let sent = || Response::new(204).cookie(cookie);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(sent)).is_ok()
    }

    #[test]
    fn a_cookie_browsers_would_drop_is_refused() {
        let new = |name: &'static str| SetCookie::new(name, "1");
        assert!(kept(new("__Host-id")));
        assert!(kept(new("__Secure-id").domain("example.com").path("/a")));
        assert!(kept(new("id").secure(false)));
        assert!(!kept(new("id").secure(false).same_site(SameSite::None)));
        assert!(!kept(new("__Secure-id").secure(false)));
        assert!(!kept(new("__host-id").secure(false)));
        assert!(!kept(new("__Host-id").domain("example.com")));
        assert!(!kept(new("__Host-id").path("/a")));
    }

    #[test]
    fn attributes_cannot_start_others() {
        let set = |f: fn(SetCookie) -> SetCookie| {
            std::panic::catch_unwind(|| f(SetCookie::new("id", "1"))).is_ok()
        };
        assert!(!set(|c| c.path("/a; Domain=x")));
        assert!(!set(|c| c.path("a")));
        assert!(!set(|c| c.path("/\r\n")));
        assert!(!set(|c| c.domain("x; Path=/")));
        assert!(!set(|c| c.domain("")));
    }
}
