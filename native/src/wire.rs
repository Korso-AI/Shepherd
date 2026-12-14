//! Contract boundary. Never include untrusted payloads in errors.
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Number, Value};

#[derive(Debug)]
pub struct WireError;
impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid Shepherd payload")
    }
}
impl std::error::Error for WireError {}

type Parsed<T> = Result<T, WireError>;

pub fn decode<T: DeserializeOwned>(raw: &[u8]) -> Result<T, WireError> {
    serde_json::from_slice(raw).map_err(|_| WireError)
}

fn parse<T: DeserializeOwned>(v: Value) -> Parsed<T> {
    serde_json::from_value(v).map_err(|_| WireError)
}

fn nullable<T>(parser: impl Fn(Value) -> Parsed<T>) -> impl Fn(Value) -> Parsed<Option<T>> {
    move |v| {
        if v.is_null() {
            Ok(None)
        } else {
            parser(v).map(Some)
        }
    }
}

fn list<T>(
    min: usize,
    max: usize,
    parser: impl Fn(Value) -> Parsed<T>,
) -> impl Fn(Value) -> Parsed<Vec<T>> {
    move |v| match v {
        Value::Array(items) if (min..=max).contains(&items.len()) => {
            items.into_iter().map(&parser).collect()
        }
        _ => Err(WireError),
    }
}

fn positive(v: Value) -> Parsed<Number> {
    v.as_f64().filter(|n| *n > 0.).ok_or(WireError)?;
    integer(v)
}

fn nonnegative(v: Value) -> Parsed<Number> {
    v.as_f64().filter(|n| *n >= 0.).ok_or(WireError)?;
    integer(v)
}

fn integer(v: Value) -> Parsed<Number> {
    v.as_f64()
        .filter(|n| n.fract() == 0. && n.abs() <= 9_007_199_254_740_991.)
        .ok_or(WireError)?;
    parse(v)
}
fn nonnegative_number(v: Value) -> Parsed<Number> {
    v.as_f64().filter(|n| *n >= 0.).ok_or(WireError)?;
    parse(v)
}

fn literal<T: DeserializeOwned>(expected: Value) -> impl Fn(Value) -> Parsed<T> {
    move |v| {
        if v == expected {
            parse(v)
        } else {
            Err(WireError)
        }
    }
}

fn trim(s: &str) -> &str {
    // ECMAScript whitespace differs from Rust at BOM and NEXT LINE.
    s.trim_matches(|c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}'))
}

pub(crate) fn uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

fn sha(s: &str) -> bool {
    (4..=64).contains(&s.len()) && s.bytes().all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f'))
}

// Zod 4.6.7 email grammar. Recheck alongside the pin.
fn email(s: &str) -> bool {
    let Some((local, domain)) = s.split_once('@') else {
        return false;
    };
    let Some((labels, tld)) = domain.rsplit_once('.') else {
        return false;
    };
    !local.is_empty()
        && !local.starts_with('.')
        && !local.ends_with(['.', '\''])
        && !local.contains("..")
        && local
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_'+-.".contains(&b))
        && labels.split('.').all(|l| {
            !l.is_empty()
                && !l.starts_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        && tld.len() >= 2
        && tld.bytes().all(|b| b.is_ascii_alphabetic())
}

fn string(
    min: usize,
    max: usize,
    remove_space: bool,
    check: fn(&str) -> bool,
) -> impl Fn(Value) -> Parsed<String> {
    move |v| {
        let Value::String(mut s) = v else {
            return Err(WireError);
        };
        if remove_space {
            s = trim(&s).to_owned()
        }
        ((min..=max).contains(&s.chars().count()) && check(&s))
            .then_some(s)
            .ok_or(WireError)
    }
}

// Keep the outer Option for omission separate from the inner Option for null.
macro_rules! field {
    (required, $value:expr, $parser:expr) => {
        ($parser)($value.ok_or(WireError)?)?
    };
    (optional, $value:expr, $parser:expr) => {
        $value.map($parser).transpose()?
    };
    (defaulted, $value:expr, $parser:expr) => {
        $value.map($parser).transpose()?.unwrap_or_default()
    };
}

// Serde's enum derive also accepts {"variant":null}. Zod accepts strings only.
macro_rules! string_enum {
    ($name:ident { $($variant:ident => $key:literal,)* }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(try_from = "String")]
        pub enum $name {
            $(#[serde(rename = $key)] $variant,)*
        }
        impl TryFrom<String> for $name {
            type Error = WireError;
            fn try_from(value: String) -> Parsed<Self> {
                match value.as_str() {
                    $($key => Ok(Self::$variant),)*
                    _ => Err(WireError),
                }
            }
        }
    };
}
macro_rules! object {
    ($name:ident { $($(#[$attr:meta])* $field:ident: $ty:ty => $mode:ident($key:literal, $parser:expr)),* $(,)? }) => {
        #[derive(Clone, Serialize, Deserialize)]
        #[serde(try_from = "Value")]
        pub struct $name {
            $($(#[$attr])* #[serde(rename = $key)] pub $field: $ty,)*
        }
        impl TryFrom<Value> for $name {
            type Error = WireError;
            fn try_from(mut value: Value) -> Parsed<Self> {
                let _map = value.as_object_mut().ok_or(WireError)?;
                Ok(Self { $($field: field!($mode, _map.remove($key), $parser),)* })
            }
        }
    };
}

include!("generated.rs");

/// Match shared canonicalizeRepo, including its fallback for malformed remotes.
pub fn canonical_repo(input: &str) -> String {
    let raw = trim(input);
    let s = raw.strip_suffix(".git").unwrap_or(raw);
    let scp = s
        .split_once('@')
        .filter(|(user, _)| !user.is_empty() && !user.contains('/'))
        .and_then(|(_, host)| host.split_once(':'))
        .filter(|(host, _)| !host.is_empty());
    let base = if scp.is_some() || s.contains("://") {
        let path = if let Some((_, path)) = scp.filter(|(_, p)| !p.is_empty()) {
            path
        } else {
            let host = s
                .split_once("://")
                .filter(|(scheme, _)| {
                    scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                        && scheme
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"+.-".contains(&b))
                })
                .map_or(s, |(_, rest)| rest);
            host.split_once('/').map_or(host, |(_, path)| path)
        };
        if path.split('/').filter(|p| !p.is_empty()).nth(1).is_some() {
            path
        } else {
            raw
        }
    } else {
        s.trim_matches('/')
    };
    base.rsplit('/')
        .find(|p| !p.is_empty())
        .unwrap_or(base)
        .to_lowercase()
}
