//! Names that were probably meant, and base64.

/// The one of `known` that `name` is most likely a typo of.
pub(crate) fn nearest<'a>(name: &str, known: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    // What a client sends is not worth a table larger than a name.
    if name.len() > 128 {
        return None;
    }
    known
        .map(|k| (distance(name, k), k))
        .filter(|&(d, k)| d <= 2 && d <= k.len() / 2)
        .min()
        .map(|(_, k)| k)
}

/// Edits (insert, delete, replace, or swap two neighbours) between two names.
fn distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut before = vec![0; b.len() + 1];
    let mut last: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut row = vec![i; b.len() + 1];
        for j in 1..=b.len() {
            let same = usize::from(a[i - 1] != b[j - 1]);
            row[j] = (last[j - 1] + same).min(last[j] + 1).min(row[j - 1] + 1);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                row[j] = row[j].min(before[j - 2] + 1);
            }
        }
        before = std::mem::replace(&mut last, row);
    }
    last[b.len()]
}

const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Base64 with padding (RFC 4648, section 4).
pub(crate) fn base64(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let bits = (0..3).fold(0u32, |bits, i| {
            bits << 8 | u32::from(chunk.get(i).copied().unwrap_or(0))
        });
        for i in 0..4 {
            out.push(if i <= chunk.len() {
                DIGITS[(bits >> (18 - 6 * i)) as usize & 63] as char
            } else {
                '='
            });
        }
    }
    out
}

/// What [`base64`] made this text of. Any other text is refused.
pub(crate) fn from_base64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let (mut bits, mut held) = (0u32, 0);
    for b in text.trim_end_matches('=').bytes() {
        let digit = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = bits << 6 | u32::from(digit);
        held += 6;
        if held >= 8 {
            held -= 8;
            out.push((bits >> held) as u8);
            bits &= (1 << held) - 1;
        }
    }
    let padded = text.len() % 4 == 0 && text.len() == out.len().div_ceil(3) * 4;
    (bits == 0 && padded).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typos() {
        let known = ["city", "days", "unit"];
        let near = |name| nearest(name, known.into_iter());
        assert_eq!(near("dya"), Some("days"));
        assert_eq!(near("dyas"), Some("days"));
        assert_eq!(near("City"), Some("city"));
        assert_eq!(near("units"), Some("unit"));
        assert_eq!(near("temperature"), None);
        assert_eq!(near(""), None);
        assert_eq!(near(&"d".repeat(1 << 20)), None);
        assert_eq!(distance("ab", "ba"), 1);
        assert_eq!(distance("kitten", "sitting"), 3);
        assert_eq!(distance("", "abc"), 3);
    }

    #[test]
    fn base64_as_in_rfc_4648() {
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("foobar", "Zm9vYmFy"),
            // From the MCP specification.
            ("Hello, 世界", "SGVsbG8sIOS4lueVjA=="),
        ] {
            assert_eq!(base64(plain.as_bytes()), encoded);
            assert_eq!(from_base64(encoded).as_deref(), Some(plain.as_bytes()));
        }
        for other in [
            "Zg", "Zg=", "Zh==", "Zg===", "Zm9v====", "Z", "=", "Zm 9", "Zm8=Zm8=", "Zm-_",
        ] {
            assert_eq!(from_base64(other), None, "{other}");
        }
    }
}
