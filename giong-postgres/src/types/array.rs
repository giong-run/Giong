//! One-dimensional arrays: `Vec<T>` and `&[T]` as `integer[]`, `text[]`...
//!
//! Parameters go in PostgreSQL's binary array format when every element
//! encodes in binary, and as an array literal (`{"a","b"}`) when the
//! elements are text the server parses (a `&str` for a `uuid[]`, say).
//! Results arrive as text, as every array column always has (see
//! [`FromSql`]), and are taken apart here; each element is then read as `T`
//! from its text.

use crate::error::Error;
use crate::protocol::Encoded;
use crate::types::{Format, FromSql, ToSql, Type};

/// The built-in array types: the array's OID, its element's OID, and the
/// array's name in SQL.
const ARRAYS: &[(u32, u32, &str)] = &[
    (1000, 16, "boolean[]"),
    (1001, 17, "bytea[]"),
    (1002, 18, "\"char\"[]"),
    (1003, 19, "name[]"),
    (1016, 20, "bigint[]"),
    (1005, 21, "smallint[]"),
    (1007, 23, "integer[]"),
    (1009, 25, "text[]"),
    (1028, 26, "oid[]"),
    (199, 114, "json[]"),
    (1021, 700, "real[]"),
    (1022, 701, "double precision[]"),
    (1014, 1042, "character[]"),
    (1015, 1043, "character varying[]"),
    (1182, 1082, "date[]"),
    (1183, 1083, "time[]"),
    (1115, 1114, "timestamp[]"),
    (1185, 1184, "timestamptz[]"),
    (1187, 1186, "interval[]"),
    (1231, 1700, "numeric[]"),
    (2951, 2950, "uuid[]"),
    (3807, 3802, "jsonb[]"),
    (1020, 603, "box[]"),
];

/// The OID of `box[]`, the one built-in array whose elements are separated
/// by `;` rather than `,`.
const BOX_ARRAY: u32 = 1020;

/// What this crate knows of a type, as an array.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Shape {
    /// A built-in array type, of this element type.
    Array(Type),
    /// A type this crate does not know (an enum's array, an extension's
    /// type...): it may be an array, of elements whose type is unknown.
    Unknown,
    /// A built-in type that is not an array.
    Scalar,
}

/// What `ty` is, as an array.
pub(crate) fn shape(ty: Type) -> Shape {
    if let Some(&(_, element, _)) = ARRAYS.iter().find(|a| a.0 == ty.oid()) {
        return Shape::Array(Type::from_oid(element));
    }
    if ty.name().is_some() {
        Shape::Scalar
    } else {
        Shape::Unknown
    }
}

/// The SQL name of a built-in array type.
pub(crate) fn name(ty: Type) -> Option<&'static str> {
    ARRAYS.iter().find(|a| a.0 == ty.oid()).map(|a| a.2)
}

fn delimiter(ty: Type) -> u8 {
    if ty.oid() == BOX_ARRAY {
        b';'
    } else {
        b','
    }
}

/// The error for a list passed where the server expects one value.
#[cold]
fn not_an_array(ty: Type) -> Error {
    Error::conversion(format!(
        "a list cannot be {}; the parameter must be an array: write `= ANY($1)` instead of \
         `IN ($1)`, or cast it in SQL (`$1::integer[]`)",
        crate::text::a(&ty.to_string())
    ))
}

/// Appends `items` as an array parameter of type `ty`.
pub(crate) fn to_sql<T: ToSql>(items: &[T], ty: Type, out: &mut Vec<u8>) -> Result<Encoded, Error> {
    let element = match shape(ty) {
        Shape::Array(element) => element,
        // An array of a type the server knows and this crate does not: its
        // elements can only go as text, in a literal.
        Shape::Unknown => return literal(items, Type::UNKNOWN, ty, out),
        Shape::Scalar => return Err(not_an_array(ty)),
    };
    let len = i32::try_from(items.len())
        .map_err(|_| Error::conversion("an array parameter has more than 2^31 elements"))?;
    let start = out.len();
    // Dimensions, the null flag (filled in below), the element type, then
    // the length and lower bound of the one dimension.
    out.extend_from_slice(&i32::from(len > 0).to_be_bytes());
    let flags = out.len();
    out.extend_from_slice(&0i32.to_be_bytes());
    out.extend_from_slice(&element.oid().to_be_bytes());
    if len > 0 {
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&1i32.to_be_bytes());
    }
    let mut nulls = false;
    for (i, item) in items.iter().enumerate() {
        let at = out.len();
        out.extend_from_slice(&[0; 4]);
        let len = match item.to_sql(element, out).map_err(|e| element_error(e, i))? {
            Encoded::Null => {
                nulls = true;
                out.truncate(at + 4);
                -1i32
            }
            Encoded::Binary => i32::try_from(out.len() - at - 4).map_err(|_| {
                Error::conversion(format!("element {} is larger than 2 GiB", i + 1))
            })?,
            // The elements are text the server parses (a string for a
            // `uuid[]`): the whole array goes as a literal instead.
            Encoded::Text => {
                out.truncate(start);
                return literal(items, element, ty, out);
            }
        };
        out[at..at + 4].copy_from_slice(&len.to_be_bytes());
    }
    if nulls {
        out[flags..flags + 4].copy_from_slice(&1i32.to_be_bytes());
    }
    Ok(Encoded::Binary)
}

/// Appends `items` as an array literal, `{"a",NULL,"b"}`, for the server to
/// parse as `ty`.
fn literal<T: ToSql>(
    items: &[T],
    element: Type,
    ty: Type,
    out: &mut Vec<u8>,
) -> Result<Encoded, Error> {
    let delimiter = delimiter(ty);
    let mut value = Vec::new();
    out.push(b'{');
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(delimiter);
        }
        value.clear();
        let how = item
            .to_sql(element, &mut value)
            .map_err(|e| element_error(e, i))?;
        match how {
            Encoded::Null => out.extend_from_slice(b"NULL"),
            // Text, or a text type's bytes, which are its text too.
            Encoded::Text => quote(&value, out),
            Encoded::Binary if element.is_text() || element == Type::UNKNOWN => quote(&value, out),
            Encoded::Binary => {
                return Err(Error::conversion(format!(
                    "element {} of the array encodes in binary while the others are text; pass \
                     every element the same way (all as strings, say)",
                    i + 1
                )))
            }
        }
    }
    out.push(b'}');
    Ok(Encoded::Text)
}

/// Appends `value` in double quotes, with `"` and `\` escaped.
fn quote(value: &[u8], out: &mut Vec<u8>) {
    out.push(b'"');
    for &b in value {
        if b == b'"' || b == b'\\' {
            out.push(b'\\');
        }
        out.push(b);
    }
    out.push(b'"');
}

fn element_error(e: Error, i: usize) -> Error {
    e.context(&format!("array element {}", i + 1))
}

/// Reads the text of an array of type `ty` as a `Vec<T>`.
pub(crate) fn from_sql<T>(ty: Type, format: Format, raw: &[u8]) -> Result<Vec<T>, Error>
where
    T: for<'b> FromSql<'b>,
{
    let element = match shape(ty) {
        Shape::Array(element) => element,
        Shape::Unknown => Type::UNKNOWN,
        Shape::Scalar => {
            return Err(Error::conversion(format!(
                "{} is not an array, so it cannot be read as a Vec{}",
                crate::text::a(&ty.to_string()),
                super::read_as(ty)
            )))
        }
    };
    if format != Format::Text {
        return Err(Error::conversion(format!(
            "{} arrived in binary, and arrays are read from their text",
            crate::text::a(&ty.to_string())
        )));
    }
    let mut items = Vec::new();
    let mut i = 0;
    parse(raw, delimiter(ty), |value| {
        let item = match value {
            None => T::from_null(element),
            Some(text) => T::from_sql(element, Format::Text, text),
        };
        items.push(item.map_err(|e| element_error(e, i))?);
        i += 1;
        Ok(())
    })?;
    Ok(items)
}

#[cold]
fn malformed(why: &str) -> Error {
    Error::conversion(format!("the array's text is malformed: {why}"))
}

/// Takes apart the text of a one-dimensional array, `{1,NULL,"a b"}`,
/// calling `each` with every element's text (unquoted and unescaped), or
/// `None` for `NULL`.
fn parse(
    raw: &[u8],
    delimiter: u8,
    mut each: impl FnMut(Option<&[u8]>) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut s = raw;
    // The bounds PostgreSQL writes when the lower bound is not 1:
    // `[0:2]={...}`. The elements are what is read.
    if s.first() == Some(&b'[') {
        let eq = s
            .iter()
            .position(|&b| b == b'=')
            .ok_or_else(|| malformed("its bounds are not followed by '='"))?;
        if s[..eq].iter().filter(|&&b| b == b'[').count() > 1 {
            return Err(multi_dimensional());
        }
        s = &s[eq + 1..];
    }
    s = s
        .strip_prefix(b"{")
        .ok_or_else(|| malformed("it does not start with '{'"))?;
    let mut value = Vec::new();
    s = skip_space(s);
    if let Some(rest) = s.strip_prefix(b"}") {
        return end(rest);
    }
    loop {
        s = skip_space(s);
        value.clear();
        let quoted = match s.first() {
            None => return Err(malformed("it ends inside an element")),
            Some(b'{') => return Err(multi_dimensional()),
            Some(b'"') => {
                s = &s[1..];
                loop {
                    match s {
                        [] => return Err(malformed("a quoted element is not closed")),
                        [b'"', rest @ ..] => {
                            s = rest;
                            break;
                        }
                        [b'\\', c, rest @ ..] => {
                            value.push(*c);
                            s = rest;
                        }
                        [b'\\'] => return Err(malformed("it ends with a backslash")),
                        [c, rest @ ..] => {
                            value.push(*c);
                            s = rest;
                        }
                    }
                }
                true
            }
            Some(_) => {
                // Unquoted: up to the delimiter or the end, without the
                // spaces around it; a backslash still escapes.
                let mut kept = 0;
                loop {
                    match s {
                        [] => return Err(malformed("it ends inside an element")),
                        [b'}', ..] => break,
                        [c, ..] if *c == delimiter => break,
                        [b'"' | b'{', ..] => {
                            return Err(malformed("an unquoted element holds a '\"' or '{'"))
                        }
                        [b'\\', c, rest @ ..] => {
                            value.push(*c);
                            kept = value.len();
                            s = rest;
                        }
                        [b'\\'] => return Err(malformed("it ends with a backslash")),
                        [c, rest @ ..] => {
                            value.push(*c);
                            if !c.is_ascii_whitespace() {
                                kept = value.len();
                            }
                            s = rest;
                        }
                    }
                }
                if kept == 0 {
                    return Err(malformed(
                        "an element is empty; write \"\" for an empty string",
                    ));
                }
                value.truncate(kept);
                false
            }
        };
        if !quoted && value.eq_ignore_ascii_case(b"NULL") {
            each(None)?;
        } else {
            each(Some(&value))?;
        }
        s = skip_space(s);
        match s {
            [b'}', rest @ ..] => return end(rest),
            [c, rest @ ..] if *c == delimiter => s = rest,
            _ => {
                return Err(malformed(
                    "an element is not followed by a delimiter or '}'",
                ))
            }
        }
    }
}

fn skip_space(mut s: &[u8]) -> &[u8] {
    while let [c, rest @ ..] = s {
        if !c.is_ascii_whitespace() {
            break;
        }
        s = rest;
    }
    s
}

fn end(rest: &[u8]) -> Result<(), Error> {
    if skip_space(rest).is_empty() {
        Ok(())
    } else {
        Err(malformed("there is more after its closing '}'"))
    }
}

#[cold]
fn multi_dimensional() -> Error {
    Error::conversion(
        "the array has more than one dimension, and only one-dimensional arrays can be read as a \
         Vec; read it as String, or flatten it in SQL (`SELECT ARRAY(SELECT unnest(col))`)",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn elements(raw: &str) -> Result<Vec<Option<String>>, Error> {
        let mut out = Vec::new();
        parse(raw.as_bytes(), b',', |v| {
            out.push(v.map(|v| String::from_utf8(v.to_vec()).unwrap()));
            Ok(())
        })?;
        Ok(out)
    }

    fn some(v: &[&str]) -> Vec<Option<String>> {
        v.iter().map(|s| Some((*s).to_owned())).collect()
    }

    #[test]
    fn array_text_is_taken_apart() {
        assert_eq!(elements("{}").unwrap(), Vec::<Option<String>>::new());
        assert_eq!(elements("{1,2,3}").unwrap(), some(&["1", "2", "3"]));
        assert_eq!(
            elements(r#"{"a b","say \"hi\"","back\\slash",NULL,"NULL",null}"#).unwrap(),
            vec![
                Some("a b".into()),
                Some("say \"hi\"".into()),
                Some("back\\slash".into()),
                None,
                Some("NULL".into()),
                None
            ]
        );
        assert_eq!(elements("{ a , b }").unwrap(), some(&["a", "b"]));
        assert_eq!(elements(r#"{"",x}"#).unwrap(), some(&["", "x"]));
        assert_eq!(elements("[0:1]={7,8}").unwrap(), some(&["7", "8"]));
        assert_eq!(elements(r"{a\,b}").unwrap(), some(&["a,b"]));
    }

    #[test]
    fn malformed_and_nested_arrays_are_refused() {
        for bad in [
            "",
            "1,2",
            "{1,2",
            "{\"a}",
            "{1,,2}",
            "{1}x",
            "{1 2\"}",
            "{\\",
            "[1:2]{1,2}",
        ] {
            assert!(elements(bad).is_err(), "{bad:?}");
        }
        for nested in ["{{1,2},{3,4}}", "[1:2][1:2]={{1,2},{3,4}}"] {
            let e = elements(nested).unwrap_err();
            assert!(e.to_string().contains("more than one dimension"), "{e}");
        }
    }

    fn enc(v: &dyn ToSql, ty: Type) -> Result<(Encoded, Vec<u8>), Error> {
        let mut out = Vec::new();
        v.to_sql(ty, &mut out).map(|e| (e, out))
    }

    const INT4_ARRAY: Type = Type(1007);
    const TEXT_ARRAY: Type = Type(1009);
    const UUID_ARRAY: Type = Type(2951);

    #[test]
    fn integer_arrays_go_in_binary() {
        let (how, bytes) = enc(&vec![1i32, 2], INT4_ARRAY).unwrap();
        assert_eq!(how, Encoded::Binary);
        let mut want = Vec::new();
        for word in [1i32, 0, 23, 2, 1, 4, 1, 4, 2] {
            want.extend_from_slice(&word.to_be_bytes());
        }
        assert_eq!(bytes, want);

        let (_, bytes) = enc(&[Some(5i64), None], INT4_ARRAY).unwrap();
        assert_eq!(&bytes[4..8], &1i32.to_be_bytes(), "the null flag");
        assert_eq!(&bytes[bytes.len() - 4..], &(-1i32).to_be_bytes());

        let (_, bytes) = enc(&Vec::<i32>::new(), INT4_ARRAY).unwrap();
        assert_eq!(bytes, [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 23]);

        let e = enc(&vec![1i64 << 40], INT4_ARRAY).unwrap_err();
        assert!(e.to_string().contains("array element 1"), "{e}");
        let e = enc(&vec![1i32], Type::INT4).unwrap_err();
        assert!(e.to_string().contains("= ANY($1)"), "{e}");
    }

    #[test]
    fn arrays_of_parsed_text_go_as_a_literal() {
        let ids = ["6c1b0a3e-0000-4000-8000-000000000000", "x\"y"];
        let (how, bytes) = enc(&ids, UUID_ARRAY).unwrap();
        assert_eq!(how, Encoded::Text);
        assert_eq!(
            bytes,
            br#"{"6c1b0a3e-0000-4000-8000-000000000000","x\"y"}"#.to_vec()
        );
        // An enum's array: the type is unknown here.
        let (how, bytes) = enc(&vec![Some("a"), None], Type(90_000)).unwrap();
        assert_eq!(how, Encoded::Text);
        assert_eq!(bytes, br#"{"a",NULL}"#.to_vec());
        // Text elements are their own binary form.
        assert_eq!(
            enc(&vec!["a".to_owned()], TEXT_ARRAY).unwrap().0,
            Encoded::Binary
        );
    }

    #[test]
    fn arrays_are_read_from_text() {
        let v: Vec<i32> = FromSql::from_sql(INT4_ARRAY, Format::Text, b"{1,-2,3}").unwrap();
        assert_eq!(v, [1, -2, 3]);
        let v: Vec<Option<i64>> = FromSql::from_sql(Type(1016), Format::Text, b"{1,NULL}").unwrap();
        assert_eq!(v, [Some(1), None]);
        let e = <Vec<i64>>::from_sql(Type(1016), Format::Text, b"{1,NULL}").unwrap_err();
        assert!(e.to_string().contains("array element 2"), "{e}");
        assert!(e.to_string().contains("Option<i64>"), "{e}");
        let v: Vec<String> = FromSql::from_sql(TEXT_ARRAY, Format::Text, br#"{a,"b c"}"#).unwrap();
        assert_eq!(v, ["a", "b c"]);
        let v: Vec<bool> = FromSql::from_sql(Type(1000), Format::Text, b"{t,f}").unwrap();
        assert_eq!(v, [true, false]);
        let v: Vec<f64> =
            FromSql::from_sql(Type(1022), Format::Text, b"{1.5,NaN,-Infinity}").unwrap();
        assert_eq!(v[0], 1.5);
        assert!(v[1].is_nan());
        assert_eq!(v[2], f64::NEG_INFINITY);
        let v: Vec<Vec<u8>> =
            FromSql::from_sql(Type(1001), Format::Text, br#"{"\\x00ff",NULL}"#).unwrap_or_default();
        assert!(v.is_empty(), "a NULL needs an Option");
        let v: Vec<Option<Vec<u8>>> =
            FromSql::from_sql(Type(1001), Format::Text, br#"{"\\x00ff",NULL}"#).unwrap();
        assert_eq!(v, [Some(vec![0, 255]), None]);
        // An enum's array reads as strings.
        let v: Vec<String> = FromSql::from_sql(Type(90_000), Format::Text, b"{red,green}").unwrap();
        assert_eq!(v, ["red", "green"]);
        let e = <Vec<String>>::from_sql(Type::TEXT, Format::Text, b"{a}").unwrap_err();
        assert!(e.to_string().contains("not an array"), "{e}");
    }
}
