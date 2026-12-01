//! Credential-shape detector for Gitea #34, independent of ingest and storage.
//!
//! Hard rule: nothing here may render, log or hash a value. Findings retain only
//! rule ids, secret-named keys and coarse shape metadata; spans stay internal.

use regex::{Regex, RegexSet};
use serde_json::Value;
use std::sync::{LazyLock, OnceLock};

use crate::pair;

pub const DETECTOR_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Rule {
    Pem,
    Prefix,
    Bearer,
    Assign,
    /// An `assign` hit with a strong value shape (ac/security G3, 2026-10-22):
    /// derived, not a pattern of its own.
    AssignStrong,
    /// An `assign` hit whose value is 32+ hex characters under a key that ends
    /// in a secret word: our own hub and guest tokens are 64 hex, two classes,
    /// so `assign-strong` cannot see them (security P2, 2026-11-01). Derived.
    AssignHexSecret,
    /// A value field paired with a secret-named name field or a sensitivity
    /// flag in the same object (ac/security F7, 2026-10-22): `crate::pair`.
    Pair,
    /// The password part of a URL's userinfo, `scheme://user:secret@host`, when
    /// it is not a placeholder. A credential-store line carries a bare token with
    /// no secret-named key or known prefix, which no other rule can see (a Gitea
    /// token reached the archive that way, 2026-11-13).
    Userinfo,
    /// An exact value an operator supplied on stdin (`hub findings ... --literal-fingerprint`),
    /// for a secret already known to be leaked and revoked. Never part of
    /// [`Rule::ALL`]: ingest does not know any value, so it never fires there.
    Literal,
}

impl Rule {
    pub const ALL: [Rule; 8] = [
        Rule::Pem,
        Rule::Prefix,
        Rule::Bearer,
        Rule::Assign,
        Rule::AssignStrong,
        Rule::AssignHexSecret,
        Rule::Pair,
        Rule::Userinfo,
    ];

    pub fn from_id(id: &str) -> Option<Rule> {
        Self::ALL
            .into_iter()
            .chain([Rule::Literal])
            .find(|r| r.id() == id)
    }

    /// Whether `rules` selects this rule. Selecting `assign` also selects
    /// `assign-strong` and `assign-hex-secret`, which are subsets of it.
    pub fn selected(self, rules: &[Rule]) -> bool {
        rules.contains(&self)
            || (matches!(self, Rule::AssignStrong | Rule::AssignHexSecret)
                && rules.contains(&Rule::Assign))
    }

    pub fn id(&self) -> &'static str {
        match self {
            Self::Pem => "pem",
            Self::Prefix => "prefix",
            Self::Bearer => "bearer",
            Self::Assign => "assign",
            Self::AssignStrong => "assign-strong",
            Self::AssignHexSecret => "assign-hex-secret",
            Self::Pair => "pair",
            Self::Userinfo => "userinfo",
            Self::Literal => "literal",
        }
    }
}

/// Contains no value, borrowed value fragment, or digest.
#[derive(Debug, PartialEq, Eq)]
pub struct Finding {
    pub rule: Rule,
    pub key: Option<String>,
    pub value_len_bucket: &'static str,
    /// Bits 0..3 indicate lowercase, uppercase, ASCII digit and symbol,
    /// respectively. Whitespace and non-letter/non-digit characters are symbols.
    pub value_classes: u8,
    /// `assign` family only: the value holds an unexpanded reference
    /// ([`is_reference`]), so it is never `assign-strong` (ac/security policy
    /// 2026-10-22).
    pub reference: bool,
    /// `assign` family only: the value holds a placeholder ([`is_placeholder`]).
    /// Reported apart, never exempted.
    pub placeholder: bool,
    /// `pair` only: `name`, `flag` or `name+flag` ([`crate::pair::Basis`]).
    pub pair_basis: Option<&'static str>,
    /// Where in a JSON message the value sat ([`block_kind`]): `text`,
    /// `tool_result`, `tool_input`, `tool_use` or `other`. `None` for plain
    /// text, which has no blocks.
    pub origin: Option<&'static str>,
}

const RULES: [Rule; 6] = [
    Rule::Pem,
    Rule::Prefix,
    Rule::Bearer,
    Rule::Assign,
    Rule::Assign,
    Rule::Userinfo,
];
/// Index of the second-pass `assign` pattern (see the comment on it).
const EXTRA_ASSIGN: usize = 4;
const PATTERNS: [&str; 6] = [
    r"-----BEGIN (?P<label>(?:[A-Z0-9]+ )*PRIVATE KEY)-----[\s\S]*?-----END (?P<end_label>(?:[A-Z0-9]+ )*PRIVATE KEY)-----",
    r"\b(?:gh[pousr]_[A-Za-z0-9_\-]{36,}|github_pat_[A-Za-z0-9_\-]{22,}|sk-ant-[A-Za-z0-9_\-]{20,}|sk-lm-[A-Za-z0-9]{8}:[A-Za-z0-9]{16,}|(?:sk-(?:bf|mw)|aiproxy-(?:ws|pi))-[A-Za-z0-9_:\-]{30,}|sk-(?:proj-)?[A-Za-z0-9_\-]{20,}|xox[abposr]-[A-Za-z0-9_\-]{10,}|AKIA[0-9A-Z]{16}\b|hv[sbr]\.[A-Za-z0-9_\-]{20,}|gl(?:pat|rt)-[A-Za-z0-9_\-]{20,}(?:\.[A-Za-z0-9_\-]+)*)",
    r"\b(?i:Bearer)[ \t]+(?P<value>[A-Za-z0-9._~+/=\-]{20,})",
    r#"\b(?P<key>[A-Za-z0-9_.\-]*(?i:PASSWORD|PASSWD|SECRET|TOKEN|API_KEY|APIKEY|PRIVATE_KEY|CREDENTIAL)[A-Za-z0-9_.\-]*)["']?[ \t]*[=:][ \t]*(?:"(?P<double>(?:\\.|[^"\\])*)"|'(?P<single>(?:\\.|[^'\\])*)'|(?P<bare>\$\{[^}\r\n]*\}|[^\s,;"'{}]+))"#,
    // The key forms only `assign-hex-secret` admits, in a pass of their own:
    // widening the pattern above made new outer candidates that swallowed an
    // inner live `assign-strong` hit (security E1). Spans from this pass that
    // overlap any other span are dropped, so the live rules' output is unchanged.
    r#"\b(?P<key>[A-Za-z0-9_.\-]*(?i:PASSW|API-KEY|BEARER)[A-Za-z0-9_.\-]*)["']?[ \t]*[=:][ \t]*(?:"(?P<double>(?:\\.|[^"\\])*)"|'(?P<single>(?:\\.|[^'\\])*)'|(?P<bare>\$\{[^}\r\n]*\}|[^\s,;"'{}]+))"#,
    // `scheme://`: where an authority starts. The userinfo is parsed by hand
    // (`userinfo_secret`): the last `@` of the authority ends it, the first `:` opens
    // the password.
    r"[A-Za-z][A-Za-z0-9+.\-]{1,15}://",
];

struct Detector {
    prefilter: RegexSet,
    patterns: [Regex; 6],
}

static DETECTOR: LazyLock<Detector> = LazyLock::new(|| Detector {
    prefilter: RegexSet::new(PATTERNS).expect("static credential prefilter must compile"),
    patterns: PATTERNS
        .map(|pattern| Regex::new(pattern).expect("static credential pattern must compile")),
});

const SECRET_NAMES: [&str; 8] = [
    "PASSWORD",
    "PASSWD",
    "SECRET",
    "TOKEN",
    "API_KEY",
    "APIKEY",
    "PRIVATE_KEY",
    "CREDENTIAL",
];
const DENIED_KEYS: [&str; 9] = [
    "tokenizer",
    "token_count",
    "tokens",
    "input_tokens",
    "output_tokens",
    "max_tokens",
    "cache_creation_input_tokens",
    "cache_read_input_tokens",
    "secret_name",
];

fn secret_key(key: &str) -> bool {
    if DENIED_KEYS
        .iter()
        .any(|denied| key.eq_ignore_ascii_case(denied))
    {
        return false;
    }
    let upper = key.to_ascii_uppercase();
    SECRET_NAMES.iter().any(|name| upper.contains(name))
}

/// One `ALL_CAPS` word that announces itself as a placeholder, as templates and
/// docs write them (`GENERATE_A_LONG_RANDOM_SECRET_FOR_M4M`). Exactly this
/// shape and nothing wider (security, #65 comment 26606): a mixed-case or
/// spaced tail after the prefix is not a placeholder.
fn placeholder_word(value: &str) -> bool {
    ["GENERATE_", "EXAMPLE_", "YOUR_", "CHANGE_ME"]
        .iter()
        .any(|p| value.starts_with(p))
        && value
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// A planted test canary: `SENTINEL-` or `CANARY-` (or `_`) at the very start,
/// upper case, as the planted-fake convention writes them (security, cchv#119
/// A4). Only the start of the value: the word inside a longer string hides
/// nothing.
fn planted_canary(value: &str) -> bool {
    ["SENTINEL-", "SENTINEL_", "CANARY-", "CANARY_"]
        .iter()
        .any(|p| value.starts_with(p))
}

pub(crate) fn placeholder(value: &str) -> bool {
    // On the untrimmed value: a spaced value is not the exact word (security E2).
    let word = placeholder_word(value);
    let value = value.trim();
    if value.starts_with("[REDACTED:")
        || word
        || value.starts_with("${{") // CI template: `${{ secrets.GITHUB_TOKEN }}`
        || value.starts_with("***")
        || planted_canary(value)
        || value
            .get(..3)
            .is_some_and(|s| s.eq_ignore_ascii_case("xxx"))
        || (value.starts_with('<') && value.ends_with('>'))
    {
        return true;
    }
    let variable = value
        .strip_prefix("${")
        .and_then(|s| s.strip_suffix('}'))
        .or_else(|| value.strip_prefix('$'));
    variable.is_some_and(|name| {
        let mut chars = name.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

fn finding(rule: Rule, key: Option<&str>, value: &str) -> Finding {
    let mut len = 0;
    let mut classes = 0;
    for c in value.chars() {
        len += 1;
        classes |= if c.is_lowercase() {
            1
        } else if c.is_uppercase() {
            2
        } else if c.is_ascii_digit() {
            4
        } else {
            8
        };
    }
    let assign = rule == Rule::Assign;
    Finding {
        rule,
        reference: assign && is_reference(value),
        placeholder: assign && is_placeholder(value),
        pair_basis: None,
        origin: None,
        key: key.map(str::to_owned),
        value_len_bucket: match len {
            0..=15 => "8-15",
            16..=31 => "16-31",
            32..=63 => "32-63",
            _ => "64+",
        },
        value_classes: classes,
    }
}

/// An unquoted value that is a call, an index or a dotted identifier path is
/// source code assigning an expression (`let token = generate_token();`,
/// `const apiKey = process.env.API_KEY;`), not a literal secret. Transcripts are
/// full of Edit/Write tool calls, and those keys are exactly the names real
/// leaks use, so key-name counts could not tell the two apart later.
fn code_expression(value: &str) -> bool {
    let identifier = |part: &str| {
        let mut chars = part.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    value.contains(['(', ')', '['])
        || (value.contains('.') && value.split('.').all(identifier))
        || rust_path(value, identifier)
}

/// A Rust path (`crate::config::token`, `Foo::bar`): every `::` segment an
/// identifier, and either rooted at `crate`, `self` or `super`, or free of
/// digits. A random secret mixes in digits, so `Zx9kQ::Lm2pR4wT` stays a
/// candidate (security, cchv#119 A1).
fn rust_path(value: &str, identifier: impl Fn(&str) -> bool) -> bool {
    let value = value.trim_end_matches(['(', ')', '`']);
    let mut segments = value.split("::");
    let first = segments.next().unwrap_or("");
    let rest: Vec<&str> = segments.collect();
    !rest.is_empty()
        && identifier(first)
        && rest.iter().all(|s| identifier(s))
        && (matches!(first, "crate" | "self" | "super")
            || !value.chars().any(|c| c.is_ascii_digit()))
}

/// A value that is wholly a bcrypt, argon2 or sha-crypt hash (shadow files,
/// cloud-init, a harness `users.conf`) is a stored hash, not a credential
/// (security 5211704d). Anchored at both ends: anything appended makes it a
/// candidate again.
pub(crate) fn password_hash(value: &str) -> bool {
    static HASH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^(?:\$2[abxy]?\$[0-9]{2}\$[./A-Za-z0-9]{53}",
            r"|\$argon2(?:id|i|d)\$v=[0-9]+\$m=[0-9]+,t=[0-9]+,p=[0-9]+\$[A-Za-z0-9+/]{11,}\$[A-Za-z0-9+/]{16,}",
            r"|\$5\$(?:rounds=[0-9]+\$)?[./A-Za-z0-9]{1,16}\$[./A-Za-z0-9]{43}",
            r"|\$6\$(?:rounds=[0-9]+\$)?[./A-Za-z0-9]{1,16}\$[./A-Za-z0-9]{86})$",
        ))
        .expect("password hash pattern")
    });
    HASH.is_match(value.trim())
}

/// A quoted capture that starts by closing something (`) ] } ,`) began at the
/// closing quote of a string literal on the key side, as in
/// `startswith("password=")), None)`: it is code. Only with a second code
/// signal (whitespace, or another bracket), because a random secret can start
/// with those characters too (security 5211704d).
fn closed_literal_code(value: &str) -> bool {
    let mut chars = value.chars();
    chars
        .next()
        .is_some_and(|c| matches!(c, ')' | ']' | '}' | ','))
        && chars.any(|c| c.is_whitespace() || "()[]{}".contains(c))
}

/// The part of a bare value before a literal backslash escape for newline,
/// carriage return or tab, when that escape is followed by the end of the value
/// or by the next `KEY=`: the two characters `\` and `n` inside a quoted source
/// string. Anywhere else they are part of the value, so a real password that
/// contains them is not cut (security, cchv#119 B2).
fn bare_value_end(value: &str) -> &str {
    let bytes = value.as_bytes();
    for i in 0..bytes.len().saturating_sub(1) {
        if bytes[i] == b'\\' && matches!(bytes[i + 1], b'n' | b'r' | b't') {
            let rest = &value[i + 2..];
            let next_key = rest.split_once('=').is_some_and(|(k, _)| {
                !k.is_empty()
                    && k.chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
            });
            if rest.is_empty() || next_key {
                return &value[..i];
            }
        }
    }
    value
}

/// `bare`: the value was unquoted text, so it may be code rather than a literal.
fn assignment_finding(key: &str, value: &str, bare: bool) -> Option<Finding> {
    let not_a_secret =
        placeholder(value) || password_hash(value) || (bare && code_expression(value));
    let hex_secret = hex_secret_key(key) && hex_value(value);
    // All-digit values are numbers, not secrets, except a 32+ hex run under a
    // secret key: hex can be all digits (security E3).
    ((secret_key(key) || hex_secret)
        && value.chars().count() >= 8
        && (hex_secret || !value.chars().all(|c| c.is_ascii_digit()))
        && !not_a_secret)
        .then(|| {
            let hit = finding(Rule::Assign, Some(key), value);
            if strong(&hit) && !hit.reference {
                Finding {
                    rule: Rule::AssignStrong,
                    ..hit
                }
            } else if hex_secret && !hit.reference {
                Finding {
                    rule: Rule::AssignHexSecret,
                    ..hit
                }
            } else {
                hit
            }
        })
}

/// Key endings under which a hex value is a secret (security P2, 2026-11-01):
/// the words of `STRONG_KEY_ENDINGS` that name a credential, plus `PASSW`,
/// `API-KEY` and `BEARER`. Ending, not containing: `sha256`, `digest`,
/// `commit` and `password_reset_id` never match.
const HEX_SECRET_KEY_ENDINGS: [&str; 9] = [
    "TOKEN", "SECRET", "PASSWORD", "PASSWD", "PASSW", "API_KEY", "API-KEY", "APIKEY", "BEARER",
];

fn hex_secret_key(key: &str) -> bool {
    if DENIED_KEYS
        .iter()
        .any(|denied| key.eq_ignore_ascii_case(denied))
    {
        return false;
    }
    let upper = key.to_ascii_uppercase();
    HEX_SECRET_KEY_ENDINGS.iter().any(|w| upper.ends_with(w))
}

/// 32 or more hexadecimal characters and nothing else.
fn hex_value(value: &str) -> bool {
    value.len() >= 32 && value.chars().all(|c| c.is_ascii_hexdigit())
}

/// Key names whose LAST word marks the value itself as the secret
/// (`NATS_PASSWORD`, `api_key`, `apiKey`), unlike `password_reset_url`.
const STRONG_KEY_ENDINGS: [&str; 5] = ["PASSWORD", "PASSWD", "TOKEN", "SECRET", "KEY"];

/// 32+ characters from all four classes, or 64+ from at least three: the shape
/// a random secret takes and code, paths and digests rarely do. From 32 to 63
/// characters, three classes also count under a key that ENDS in a secret word:
/// a generated alphanumeric password has no symbol (ac/security 42, option a').
fn strong(hit: &Finding) -> bool {
    let classes = hit.value_classes.count_ones();
    let word_final_key = hit.key.as_deref().is_some_and(|k| {
        let upper = k.to_ascii_uppercase();
        STRONG_KEY_ENDINGS.iter().any(|w| upper.ends_with(w))
    });
    match hit.value_len_bucket {
        "32-63" => classes == 4 || (classes == 3 && word_final_key),
        "64+" => classes >= 3,
        _ => false,
    }
}

// Byte offsets never escape the detector. No secret is copied into a span.
struct Span {
    start: usize,
    end: usize,
    finding: Finding,
    /// False for a repeat of a `pair` value already counted in this text: it is
    /// still replaced, but reported once (security policy § 5).
    counted: bool,
}

/// A file name that merely starts with a hyphenated key prefix (GitLab's, or
/// the client-key prefixes infra issues), not a token: lowercase words and
/// numbers joined by hyphens (at least two segments, the first a word), with
/// an optional lowercase extension. A real tail is random mixed case.
fn hyphenated_file_name(value: &str) -> bool {
    let Some(tail) = [
        "glpat-",
        "glrt-",
        "sk-bf-",
        "sk-mw-",
        "aiproxy-ws-",
        "aiproxy-pi-",
    ]
    .iter()
    .find_map(|prefix| value.strip_prefix(prefix)) else {
        return false;
    };
    let lower_alnum = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    };
    let (stem, extensions) = tail.split_once('.').unwrap_or((tail, ""));
    let segments: Vec<&str> = stem.split('-').collect();
    // A UUID or hex tail is a key whose first segment happens to be letters
    // a-f (1 in ~2,600 UUIDs), not a file name (ac/security 2026-10-27). A run
    // of digits alone is a date or an id in a file name, as GitLab backups had.
    let hex = |s: &str| s.bytes().all(|b| b.is_ascii_hexdigit());
    let uuid =
        segments.iter().map(|s| s.len()).eq([8, 4, 4, 4, 12]) && segments.iter().all(|s| hex(s));
    let hex_run = |s: &&str| s.len() >= 8 && hex(s) && s.bytes().any(|b| b.is_ascii_alphabetic());
    !uuid
        && !segments.iter().any(hex_run)
        && segments.len() >= 2
        && segments[0].len() >= 3
        && segments[0].bytes().all(|b| b.is_ascii_lowercase())
        && segments.iter().all(|s| lower_alnum(s))
        && (extensions.is_empty() || extensions.split('.').all(lower_alnum))
}

/// A PEM block whose body holds fewer than 40 base64 characters: a docs page's
/// `...` or `<key>` between the lines, never a key. The smallest real private
/// key body, Ed25519 PKCS#8, is 64 (ac/security 2026-10-27).
fn pem_without_key(captures: &regex::Captures<'_>) -> bool {
    let (Some(label), Some(end_label)) = (captures.name("label"), captures.name("end_label"))
    else {
        return false;
    };
    let body_start = label.end() + "-----".len();
    let body_end = end_label.start() - "-----END ".len();
    let body = captures.get(0).map_or("", |m| {
        let base = m.start();
        m.as_str()
            .get(body_start - base..body_end - base)
            .unwrap_or("")
    });
    body.bytes()
        .filter(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
        .count()
        < 40
}

/// AWS's documentation example access keys (`AKIA…EXAMPLE`), printed on every
/// AWS docs page that shows a credential. AWS issues random key ids, so a real
/// one ending in the word `EXAMPLE` is a 1-in-32^7 accident.
fn aws_documentation_example(value: &str) -> bool {
    value.starts_with("AKIA") && value.ends_with("EXAMPLE")
}

/// The prefix rule's leading token marker, stripped before judging the payload.
static PREFIX_HEAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:gh[pousr]_|github_pat_|sk-ant-|sk-lm-|sk-proj-|sk-bf-|sk-mw-|aiproxy-ws-|aiproxy-pi-|sk-|xox[abposr]-|AKIA|hv[sbr]\.|gl(?:pat|rt)-)")
        .expect("static prefix head must compile")
});

/// A placeholder (`XXXX…`) or a same-length mask of a token (letters to `A`/`a`,
/// digits to `9`): 16+ payload characters drawn from three or fewer distinct
/// ones. A random payload that long essentially never does (below 1e-13).
fn mask_or_placeholder(value: &str) -> bool {
    let payload = PREFIX_HEAD
        .find(value)
        .map_or(value, |head| &value[head.end()..]);
    let chars: Vec<u8> = payload.bytes().filter(u8::is_ascii_alphanumeric).collect();
    let mut distinct = chars.clone();
    distinct.sort_unstable();
    distinct.dedup();
    chars.len() >= 16 && distinct.len() <= 3
}

/// How far past `scheme://` the authority is read: a bound, so one `://` costs a
/// fixed amount and the scan stays linear.
const AUTHORITY_LIMIT: usize = 512;

/// A display mask that elides its middle between two short ends: `ab12...cd34`.
fn display_mask(value: &str) -> bool {
    let (head, tail) = if let Some(at) = value.find("..") {
        (&value[..at], value[at..].trim_start_matches('.'))
    } else if let Some(at) = value.find('\u{2026}') {
        (&value[..at], &value[at + '\u{2026}'.len_utf8()..])
    } else {
        return false;
    };
    let end =
        |part: &str| (1..=6).contains(&part.chars().count()) && !part.contains(['.', '\u{2026}']);
    end(head) && end(tail)
}

/// Whether a user name with no password is itself a token: 40 or 64 hex
/// characters, or 20 and more characters of three classes with no dot.
fn token_user(user: &str) -> bool {
    if matches!(user.len(), 40 | 64) && user.bytes().all(|b| b.is_ascii_hexdigit()) {
        return true;
    }
    let (mut lower, mut upper, mut digit, mut other) = (false, false, false, false);
    for c in user.chars() {
        lower |= c.is_ascii_lowercase();
        upper |= c.is_ascii_uppercase();
        digit |= c.is_ascii_digit();
        other |= !c.is_ascii_alphanumeric();
    }
    user.chars().count() >= 20
        && !user.contains('.')
        && [lower, upper, digit, other]
            .into_iter()
            .filter(|c| *c)
            .count()
            >= 3
}

/// A password that documents a shape: an existing marker, a shell variable, a
/// whole-value run of `*`, or a short display mask. Everything else is a secret,
/// including words like `changeme` that are real passwords in a homelab.
fn userinfo_template(secret: &str) -> bool {
    secret.starts_with("[REDACTED:")
        || secret.starts_with('$')
        || secret.bytes().all(|b| b == b'*')
        || display_mask(secret)
}

/// The byte range of the secret in `scheme://user:secret@host`, with `from` just
/// past the `://`. The authority ends at `/`, `?`, `#`, a quote, an angle bracket,
/// a brace, a backslash or whitespace; its last `@` ends the userinfo and its first
/// `:` opens the password. Without a `:` the userinfo is a secret only when it is
/// token-shaped (`https://<token>@host`).
fn userinfo_secret(text: &str, from: usize) -> Option<(usize, usize)> {
    let rest = &text[from..];
    let mut end = rest.len();
    let mut last_at = None;
    for (i, c) in rest.char_indices() {
        if i >= AUTHORITY_LIMIT
            || c.is_whitespace()
            || matches!(
                c,
                '/' | '?' | '#' | '"' | '\'' | '<' | '>' | '\\' | '{' | '}'
            )
        {
            end = i;
            break;
        }
        if c == '@' {
            last_at = Some(i);
        }
    }
    let at = last_at?;
    let host = rest[at + 1..end].chars().next()?;
    if !(host.is_ascii_alphanumeric() || host == '[') {
        return None;
    }
    let userinfo = &rest[..at];
    match userinfo.find(':') {
        Some(colon) => {
            let secret = &userinfo[colon + 1..];
            (secret.chars().count() >= 8 && !userinfo_template(secret))
                .then_some((from + colon + 1, from + at))
        }
        None => (token_user(userinfo) && !userinfo_template(userinfo)).then_some((from, from + at)),
    }
}

fn spans(text: &str) -> Vec<Span> {
    let mut spans = Vec::new();
    let mut extra: Vec<Span> = Vec::new();
    let mut seen_userinfo: Vec<&str> = Vec::new();
    for index in DETECTOR.prefilter.matches(text) {
        let rule = RULES[index];
        for captures in DETECTOR.patterns[index].captures_iter(text) {
            let mut value_end = None;
            let (value, hit) = match rule {
                Rule::Pem => {
                    if captures["label"] != captures["end_label"] || pem_without_key(&captures) {
                        continue;
                    }
                    let value = captures.get(0).expect("whole PEM match");
                    (value, finding(rule, None, value.as_str()))
                }
                Rule::Prefix => {
                    let value = captures.get(0).expect("whole prefix match");
                    // A short specialised token must not fall back to the generic
                    // sk- alternative (whose optional proj- can also backtrack).
                    if ["sk-ant-", "sk-proj-"].iter().any(|prefix| {
                        value
                            .as_str()
                            .strip_prefix(prefix)
                            .is_some_and(|v| v.len() < 20)
                    }) || hyphenated_file_name(value.as_str())
                        || mask_or_placeholder(value.as_str())
                        || aws_documentation_example(value.as_str())
                    {
                        continue;
                    }
                    (value, finding(rule, None, value.as_str()))
                }
                Rule::Bearer => {
                    let value = captures.name("value").expect("bearer value capture");
                    (value, finding(rule, None, value.as_str()))
                }
                // Derived from an `assign` hit below; never a pattern of its own.
                Rule::AssignStrong => unreachable!("assign-strong has no pattern"),
                Rule::AssignHexSecret => unreachable!("assign-hex-secret has no pattern"),
                Rule::Pair => unreachable!("pair spans come from crate::pair"),
                Rule::Literal => unreachable!("literal spans come from `literal_spans`"),
                Rule::Userinfo => {
                    let scheme_end = captures.get(0).expect("scheme match").end();
                    if let Some((start, end)) = userinfo_secret(text, scheme_end) {
                        // Exact repeats of the secret are replaced with it, as `pair`
                        // does, and counted once.
                        let secret = &text[start..end];
                        // A secret seen on an earlier capture already has every
                        // span; this capture only adds its own counted one, so the
                        // scan stays linear in the number of URLs.
                        if seen_userinfo.contains(&secret) {
                            spans.push(Span {
                                start,
                                end,
                                finding: finding(rule, None, secret),
                                counted: true,
                            });
                            continue;
                        }
                        seen_userinfo.push(secret);
                        // A short one-class value (`postgres`) is replaced where it
                        // is the password only, never in the rest of the text.
                        let repeats = if repeat_eligible(secret) {
                            text.match_indices(secret).map(|(at, _)| at).collect()
                        } else {
                            vec![start]
                        };
                        for at in repeats {
                            spans.push(Span {
                                start: at,
                                end: at + secret.len(),
                                finding: finding(rule, None, secret),
                                counted: at == start,
                            });
                        }
                    }
                    continue;
                }
                Rule::Assign => {
                    let value = captures
                        .name("double")
                        .or_else(|| captures.name("single"))
                        .or_else(|| captures.name("bare"))
                        .expect("assignment value capture");
                    let bare = captures.name("bare").is_some();
                    if !bare && closed_literal_code(value.as_str()) {
                        continue;
                    }
                    // A bare value ends at a literal `\n`, `\r` or `\t` escape: it
                    // is the next line of a quoted source string, not more of the
                    // value (security, cchv#119 A3).
                    let text = if bare {
                        bare_value_end(value.as_str())
                    } else {
                        value.as_str()
                    };
                    let Some(hit) = assignment_finding(&captures["key"], text, bare) else {
                        continue;
                    };
                    value_end = Some(value.start() + text.len());
                    (value, hit)
                }
            };
            let span = Span {
                start: value.start(),
                end: value_end.unwrap_or_else(|| value.end()),
                finding: hit,
                counted: true,
            };
            if index == EXTRA_ASSIGN {
                extra.push(span);
            } else {
                spans.push(span);
            }
        }
    }
    pair_spans(text, &mut spans);
    literal_spans(text, &mut spans);
    // Second pass: keep a hit from the extra key forms only where no other
    // span touches it, so it can add an assign-hex-secret but never change
    // what the live rules redact.
    extra.retain(|e| !spans.iter().any(|s| s.start < e.end && e.start < s.end));
    spans.extend(extra);
    // Enclosing spans first; ties retain pem/prefix/bearer/assign precedence.
    spans.sort_by_key(|span| (span.start, std::cmp::Reverse(span.end)));
    spans
}

/// The shortest value `--literal-fingerprint` accepts: a shorter one would shred
/// ordinary text instead of one secret.
pub const MIN_LITERAL_LEN: usize = 16;

static LITERALS: OnceLock<Vec<String>> = OnceLock::new();

/// Give the detector the exact values a one-off cleanup must find, once per
/// process. Each must be at least [`MIN_LITERAL_LEN`] bytes; the list is never
/// printed, logged or stored.
pub fn set_literals(values: Vec<String>) -> Result<(), &'static str> {
    if values.is_empty() {
        return Err("no value given");
    }
    if values.iter().any(|v| v.len() < MIN_LITERAL_LEN) {
        return Err("a value is shorter than the 16-byte minimum");
    }
    LITERALS
        .set(values)
        .map_err(|_| "literal values were already set in this process")
}

/// `literal` spans: every occurrence of each operator-supplied value, counted
/// once per occurrence. None unless [`set_literals`] ran.
fn literal_spans(text: &str, spans: &mut Vec<Span>) {
    let Some(values) = LITERALS.get() else {
        return;
    };
    for value in values {
        for (at, _) in text.match_indices(value.as_str()) {
            spans.push(Span {
                start: at,
                end: at + value.len(),
                finding: finding(Rule::Literal, None, value),
                counted: true,
            });
        }
    }
}

/// `pair` spans: each detected value, plus every other occurrence of it in the
/// text (replaced, not counted again).
fn pair_spans(text: &str, spans: &mut Vec<Span>) {
    let hits = pair::text_pairs(text);
    let mut counted: Vec<&str> = Vec::new();
    for hit in &hits {
        let value = &text[hit.start..hit.end];
        if counted.contains(&value) {
            continue;
        }
        counted.push(value);
        for (at, _) in text.match_indices(value) {
            spans.push(Span {
                start: at,
                end: at + value.len(),
                finding: pair_finding(&hit.name, value, hit.basis),
                counted: at == hit.start,
            });
        }
    }
}

/// Whether exact bare repeats of a `userinfo` secret are replaced too: 12 or
/// more characters, or at least two character classes. A short one-class word
/// (`postgres`) would rewrite ordinary text (security P3 R2).
fn repeat_eligible(value: &str) -> bool {
    value.chars().count() >= 12
        || finding(Rule::Userinfo, None, value)
            .value_classes
            .count_ones()
            >= 2
}

fn pair_finding(name: &str, value: &str, basis: pair::Basis) -> Finding {
    Finding {
        pair_basis: Some(basis.id()),
        ..finding(Rule::Pair, Some(name), value)
    }
}

/// Scan every rule; return metadata only, including overlapping detections.
/// Detection paired with each hit's matched value, for the keyed fingerprints of
/// `findings dry-run --fingerprint-key-file` only: the caller hashes the value
/// at once and keeps nothing else. `Finding` itself stays free of values.
pub(crate) fn scan_values(text: &str) -> Vec<(Finding, &str)> {
    spans(text)
        .into_iter()
        .filter(|span| span.counted)
        .map(|span| {
            let value = &text[span.start..span.end];
            (span.finding, value)
        })
        .collect()
}

/// Where in a message a value sat, for the dry run's inventory: the kind of the
/// nearest typed content block, and the `tool_use_id` that links a tool result
/// back to the call that produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    /// `tool_result`, `tool_input`, `text` or `other`.
    pub kind: &'static str,
    pub tool_use_id: Option<String>,
}

impl Origin {
    const OTHER: Origin = Origin {
        kind: "other",
        tool_use_id: None,
    };
}

/// [`scan_values`] over a JSON value, walked as [`redact_json`] walks it, with
/// the [`Origin`] of each hit.
pub(crate) fn json_values(v: &Value) -> Vec<(Finding, String, Origin)> {
    fn walk(v: &Value, key: Option<&str>, at: &Origin, out: &mut Vec<(Finding, String, Origin)>) {
        match v {
            Value::String(text) => {
                if let Some(hit) = key.and_then(|key| assignment_finding(key, text, false)) {
                    out.push((hit, text.clone(), at.clone()));
                }
                out.extend(
                    scan_values(text)
                        .into_iter()
                        .map(|(f, value)| (f, value.to_owned(), at.clone())),
                );
            }
            Value::Array(values) => {
                for value in values {
                    walk(value, None, at, out);
                }
            }
            Value::Object(values) => {
                let here = block_origin(values).unwrap_or_else(|| at.clone());
                if let Some(p) = pair::object_pair(values) {
                    for key in &p.value_keys {
                        if let Some(text) = values.get(key).and_then(Value::as_str) {
                            out.push((
                                pair_finding(&p.name, text, p.basis),
                                text.to_owned(),
                                here.clone(),
                            ));
                        }
                    }
                }
                for (key, value) in values {
                    let child = Origin {
                        kind: child_kind(here.kind, key),
                        tool_use_id: if key == "toolUseResult" {
                            only_tool_use_id(values)
                        } else {
                            here.tool_use_id.clone()
                        },
                    };
                    walk(value, Some(key), &child, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(v, None, &Origin::OTHER, &mut out);
    out
}

/// The origin kind a typed content block sets for everything inside it.
fn block_kind(block: &serde_json::Map<String, Value>) -> Option<&'static str> {
    match block.get("type").and_then(Value::as_str)? {
        "tool_result" => Some("tool_result"),
        "tool_use" => Some("tool_use"),
        "text" | "thinking" => Some("text"),
        _ => None,
    }
}

/// The origin kind of the value under `key` in an object of kind `here`.
fn child_kind(here: &'static str, key: &str) -> &'static str {
    match (here, key) {
        // A Claude transcript line keeps the structured tool result beside the
        // message, not inside its tool_result block.
        (_, "toolUseResult") => "tool_result",
        ("tool_use", "input") => "tool_input",
        ("tool_use", _) => "other",
        _ => here,
    }
}

/// [`block_kind`] with the `tool_use_id` that links a result to its call.
fn block_origin(block: &serde_json::Map<String, Value>) -> Option<Origin> {
    let kind = block_kind(block)?;
    let field = match kind {
        "tool_result" => "tool_use_id",
        "tool_use" => "id",
        _ => {
            return Some(Origin {
                kind,
                tool_use_id: None,
            })
        }
    };
    Some(Origin {
        kind,
        tool_use_id: block.get(field).and_then(Value::as_str).map(str::to_owned),
    })
}

/// The single `tool_use_id` among a message's `tool_result` blocks, if there is
/// exactly one. Stored `raw` keeps the blocks at `content`; a transcript line
/// keeps them at `message.content`.
fn only_tool_use_id(line: &serde_json::Map<String, Value>) -> Option<String> {
    let blocks = line
        .get("content")
        .or_else(|| line.get("message")?.get("content"))?
        .as_array()?;
    let mut ids = blocks.iter().filter_map(|b| {
        (b.get("type")? == "tool_result")
            .then(|| b.get("tool_use_id")?.as_str())
            .flatten()
    });
    let first = ids.next()?;
    ids.next().is_none().then(|| first.to_owned())
}

/// An unexpanded reference to a value held elsewhere: `${VAR}`, `$(cmd)`,
/// `%VAR%`, `{{ var }}` or `#{var}`. ac/security policy 2026-10-22: such a value
/// is not itself the secret.
pub fn is_reference(value: &str) -> bool {
    static PERCENT_VAR: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"%[A-Za-z_][A-Za-z0-9_]*%").expect("percent var pattern"));
    static ESCAPED_DOLLAR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\\\$(?:\{[^}]*\}|\([^)]*\)|[A-Za-z_][A-Za-z0-9_]*)(?:$|[^A-Za-z0-9_])")
            .expect("escaped dollar pattern")
    });
    ["${", "$(", "{{", "#{"].iter().any(|m| value.contains(m))
        || value.starts_with("op://") // a 1Password reference (security, cchv#119 A5)
        || PERCENT_VAR.is_match(value)
        || ESCAPED_DOLLAR.is_match(value)
}

/// A stand-in for a value: `xxx`, `changeme`, `example`, `dummy`, `redacted`,
/// `<...>` or `***`, case-insensitive. Reported, never exempted (ac/security
/// policy 2026-10-22): a real secret can sit next to the word.
pub fn is_placeholder(value: &str) -> bool {
    static ANGLE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"<[A-Za-z][^<>\n]*>").expect("angle placeholder pattern"));
    let lower = value.to_ascii_lowercase();
    ["xxx", "changeme", "example", "dummy", "redacted", "***"]
        .iter()
        .any(|m| lower.contains(m))
        || ANGLE.is_match(value)
}

pub fn scan(text: &str) -> Vec<Finding> {
    spans(text)
        .into_iter()
        .filter(|span| span.counted)
        .map(|span| span.finding)
        .collect()
}

/// Replace values for the selected rules and return findings for ALL rules.
/// Overlapping replacements share the enclosing/leftmost span's marker.
pub fn redact(text: &str, rules: &[Rule]) -> (String, Vec<Finding>) {
    let spans = spans(text);
    let mut replacements: Vec<(usize, usize, Rule)> = Vec::new();
    for span in &spans {
        if !span.finding.rule.selected(rules) {
            continue;
        }
        if let Some(last) = replacements.last_mut() {
            if span.start < last.1 {
                last.1 = last.1.max(span.end);
                continue;
            }
        }
        replacements.push((span.start, span.end, span.finding.rule));
    }
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0;
    for (start, end, rule) in replacements {
        output.push_str(&text[cursor..start]);
        output.push_str("[REDACTED:");
        output.push_str(rule.id());
        output.push(']');
        cursor = end;
    }
    output.push_str(&text[cursor..]);
    let findings = spans
        .into_iter()
        .filter(|span| span.counted)
        .map(|span| span.finding)
        .collect();
    (output, findings)
}

/// Walk string leaves and secret-named object keys paired with string values.
/// Keys and non-string leaves are preserved. Findings include flag-only rules.
pub fn redact_json(v: &mut Value, rules: &[Rule]) -> Vec<Finding> {
    fn walk(
        v: &mut Value,
        key: Option<&str>,
        at: &'static str,
        rules: &[Rule],
        hits: &mut Vec<Finding>,
    ) {
        let start = hits.len();
        match v {
            Value::String(text) => {
                let assignment = key.and_then(|key| assignment_finding(key, text, false));
                let replace_whole = assignment
                    .as_ref()
                    .filter(|a| a.rule.selected(rules))
                    .map(|a| a.rule);
                // Flag-only (the ingest default) must not rebuild every string
                // leaf of every message: scan without allocating a copy.
                let leaf_hits = if replace_whole.is_some() || rules.is_empty() {
                    scan(text)
                } else {
                    let (redacted, leaf_hits) = redact(text, rules);
                    *text = redacted;
                    leaf_hits
                };
                if let Some(rule) = replace_whole {
                    *text = format!("[REDACTED:{}]", rule.id());
                }
                hits.extend(assignment);
                hits.extend(leaf_hits);
            }
            Value::Array(values) => {
                for value in values {
                    walk(value, None, at, rules, hits);
                }
            }
            Value::Object(values) => {
                let here = block_kind(values).unwrap_or(at);
                // A structured name/value object: judge its value fields as a pair.
                let pair = pair::object_pair(values);
                for (key, value) in values.iter_mut() {
                    if let (Some(p), Value::String(text)) = (&pair, &mut *value) {
                        if p.value_keys.contains(key) {
                            hits.push(Finding {
                                origin: Some(here),
                                ..pair_finding(&p.name, text, p.basis)
                            });
                            if Rule::Pair.selected(rules) {
                                "[REDACTED:pair]".clone_into(text);
                                continue;
                            }
                        }
                    }
                    walk(value, Some(key), child_kind(here, key), rules, hits);
                }
            }
            _ => {}
        }
        if matches!(v, Value::String(_)) {
            for hit in &mut hits[start..] {
                hit.origin = Some(at);
            }
        }
    }
    let mut hits = Vec::new();
    walk(v, None, "other", rules, &mut hits);
    hits
}

/// One stored field's detections for one rule, as ingest records them.
/// Like `Finding`, it carries no value, fragment or digest.
#[derive(Debug, PartialEq, Eq)]
pub struct FieldHits {
    /// `raw`, `content` or `search_text`.
    pub field: &'static str,
    pub rule: Rule,
    pub hits: u32,
    /// Of `hits`, those whose value holds a reference or a placeholder.
    pub reference_hits: u32,
    pub placeholder_hits: u32,
    /// Secret-NAMED keys (`assign` only), deduplicated, at most `MAX_KEY_NAMES`.
    pub key_names: Vec<String>,
    /// Whether this rule replaced the value(s) before storage.
    pub redacted: bool,
    /// The distinct [`Finding::origin`]s of the hits, sorted; empty for
    /// `search_text`.
    pub origins: Vec<&'static str>,
}

const MAX_KEY_NAMES: usize = 8;

fn group(field: &'static str, findings: Vec<Finding>, redact_rules: &[Rule]) -> Vec<FieldHits> {
    let mut out: Vec<FieldHits> = Vec::new();
    for f in findings {
        let entry = if let Some(e) = out.iter_mut().find(|e| e.rule == f.rule) {
            e
        } else {
            out.push(FieldHits {
                field,
                rule: f.rule,
                hits: 0,
                reference_hits: 0,
                placeholder_hits: 0,
                key_names: Vec::new(),
                redacted: f.rule.selected(redact_rules),
                origins: Vec::new(),
            });
            out.last_mut().expect("just pushed")
        };
        entry.hits += 1;
        entry.reference_hits += u32::from(f.reference);
        entry.placeholder_hits += u32::from(f.placeholder);
        if let Some(o) = f.origin {
            if let Err(at) = entry.origins.binary_search(&o) {
                entry.origins.insert(at, o);
            }
        }
        if let Some(k) = f.key {
            if entry.key_names.len() < MAX_KEY_NAMES && !entry.key_names.contains(&k) {
                entry.key_names.push(k);
            }
        }
    }
    out
}

/// Scan the three fields ingest stores for a message, replacing values in
/// place for `redact_rules` only, and return what was found per field and
/// rule. With no redact rules nothing is modified (flag-only).
pub fn apply_to_message(
    raw: &mut Value,
    content: Option<&mut Value>,
    search_text: Option<&mut String>,
    redact_rules: &[Rule],
) -> Vec<FieldHits> {
    // A token found as a `userinfo` secret in one leaf can sit bare in another leaf
    // or field, where no rule sees it. Remember each value (in memory only) and
    // replace its exact repeats across the message's text once the rules have run.
    let userinfo = if Rule::Userinfo.selected(redact_rules) {
        let mut values = userinfo_values(raw);
        if let Some(c) = content.as_deref() {
            values.extend(userinfo_values(c));
        }
        if let Some(t) = search_text.as_deref() {
            values.extend(
                scan_values(t)
                    .into_iter()
                    .filter(|(f, _)| f.rule == Rule::Userinfo)
                    .map(|(_, v)| v.to_owned()),
            );
        }
        // Longest first, so a secret that is a prefix of another cannot leave
        // the longer one's tail behind.
        values.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        values.dedup();
        values.retain(|v| repeat_eligible(v));
        values
    } else {
        Vec::new()
    };
    let mut out = group("raw", redact_json(raw, redact_rules), redact_rules);
    replace_repeats(raw, &userinfo);
    if let Some(c) = content {
        out.extend(group("content", redact_json(c, redact_rules), redact_rules));
        replace_repeats(c, &userinfo);
    }
    if let Some(t) = search_text {
        let (redacted, findings) = redact(t, redact_rules);
        if !redact_rules.is_empty() {
            *t = redacted;
        }
        for value in &userinfo {
            if t.contains(value.as_str()) {
                *t = t.replace(value.as_str(), USERINFO_MARKER);
            }
        }
        out.extend(group("search_text", findings, redact_rules));
    }
    out
}

const STRUCTURAL_KEYS: [&str; 8] = [
    "type",
    "id",
    "uuid",
    "tool_use_id",
    "session_id",
    "sessionId",
    "cwd",
    "message_id",
];

const USERINFO_MARKER: &str = "[REDACTED:userinfo]";

fn userinfo_values(v: &Value) -> Vec<String> {
    json_values(v)
        .into_iter()
        .filter(|(f, _, _)| f.rule == Rule::Userinfo)
        .map(|(_, value, _)| value)
        .collect()
}

/// Replace exact repeats of `values` in every string leaf. Object keys are not
/// covered, and neither are other messages.
fn replace_repeats(v: &mut Value, values: &[String]) {
    if values.is_empty() {
        return;
    }
    match v {
        Value::String(text) => {
            for value in values {
                if text.contains(value.as_str()) {
                    *text = text.replace(value.as_str(), USERINFO_MARKER);
                }
            }
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| replace_repeats(item, values)),
        Value::Object(map) => {
            for (key, item) in map.iter_mut() {
                // Structural string fields (`type`, `cwd`, ids) are never secrets.
                if matches!(item, Value::String(_)) && STRUCTURAL_KEYS.contains(&key.as_str()) {
                    continue;
                }
                replace_repeats(item, values);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    const PREFIXES: [(&str, usize); 24] = [
        ("ghp_", 36),
        ("gho_", 36),
        ("ghu_", 36),
        ("ghs_", 36),
        ("ghr_", 36),
        ("github_pat_", 22),
        ("sk-ant-", 20),
        ("sk-", 20),
        ("sk-proj-", 20),
        ("xoxa-", 10),
        ("xoxb-", 10),
        ("xoxp-", 10),
        ("xoxo-", 10),
        ("xoxs-", 10),
        ("xoxr-", 10),
        ("AKIA", 16),
        ("hvs.", 20),
        ("hvb.", 20),
        ("hvr.", 20),
        ("glpat-", 20),
        ("glrt-", 20),
        ("aiproxy-ws-", 30),
        ("aiproxy-pi-", 30),
        ("sk-proj-", 64),
    ];

    // Fixed-seed LCG: all credential-shaped payloads are built at runtime.
    fn synthetic(len: usize, alphabet: &[u8]) -> String {
        let mut seed = 0x34_cc_u64;
        (0..len)
            .map(|_| {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                char::from(alphabet[((seed >> 32) as usize) % alphabet.len()])
            })
            .collect()
    }

    fn token(prefix: &str, len: usize) -> String {
        let alphabet = if prefix == "AKIA" {
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789".as_slice()
        } else {
            ALPHABET
        };
        format!("{prefix}{}", synthetic(len, alphabet))
    }

    fn pem(label: &str) -> String {
        format!(
            "-----BEGIN {label} PRIVATE KEY-----\n{}\n-----END {label} PRIVATE KEY-----",
            synthetic(96, ALPHABET)
        )
    }

    fn check(condition: bool, rule: Rule, fixture: &str) {
        assert!(condition, "rule {} fixture {fixture}", rule.id());
    }

    fn no_value(hits: &[Finding], value: &str, fixture: &str) {
        // Inspect fields directly, so even a regressed finding cannot render a
        // value. Check complete values and every meaningful eight-byte fragment.
        for hit in hits {
            for metadata in [
                hit.rule.id(),
                hit.key.as_deref().unwrap_or(""),
                hit.value_len_bucket,
            ] {
                check(!metadata.contains(value), hit.rule, fixture);
                for fragment in value.as_bytes().windows(8) {
                    if let Ok(fragment) = std::str::from_utf8(fragment) {
                        check(!metadata.contains(fragment), hit.rule, fixture);
                    }
                }
            }
        }
    }

    fn positive(text: &str, value: &str, rule: Rule, fixture: &str, expected: &str) {
        let scanned = scan(text);
        check(scanned.iter().any(|hit| hit.rule == rule), rule, fixture);
        no_value(&scanned, value, fixture);
        let (output, hits) = redact(text, &RULES);
        check(output == expected, rule, fixture);
        check(!output.contains(value), rule, fixture);
        check(hits == scanned, rule, fixture);
        no_value(&hits, value, fixture);
        let (again, again_hits) = redact(&output, &RULES);
        check(again == output, rule, fixture);
        assert_eq!(again_hits.len(), 0, "rule {} fixture {fixture}", rule.id());
    }

    #[test]
    fn pem_positive() {
        for label in ["OPENSSH", "RSA"] {
            let value = pem(label);
            positive(
                &format!("before\n{value}\nafter"),
                &value,
                Rule::Pem,
                label,
                "before\n[REDACTED:pem]\nafter",
            );
        }
    }

    #[test]
    fn prefix_positive() {
        for (prefix, len) in PREFIXES {
            let value = token(prefix, len);
            positive(
                &format!("before {value} after"),
                &value,
                Rule::Prefix,
                prefix,
                "before [REDACTED:prefix] after",
            );
        }
    }

    // LM Studio keys are `sk-lm-<8>:<20>`: the colon ends the generic sk- run at
    // 11 chars, under its 20-char floor, so one was stored in clear (Gitea #64).
    #[test]
    fn lm_studio_colon_form() {
        let value = format!(
            "sk-lm-{}:{}",
            synthetic(8, ALPHABET),
            synthetic(20, ALPHABET)
        );
        positive(
            &format!(r#"{{"apiKey":"{value}"}}"#),
            &value,
            Rule::Prefix,
            "sk-lm-",
            r#"{"apiKey":"[REDACTED:prefix]"}"#,
        );
        positive(
            &format!("export LM_KEY {value} now"),
            &value,
            Rule::Prefix,
            "sk-lm- bare",
            "export LM_KEY [REDACTED:prefix] now",
        );
        for (fixture, text) in [
            (
                "short tail",
                format!(
                    "sk-lm-{}:{}",
                    synthetic(8, ALPHABET),
                    synthetic(15, ALPHABET)
                ),
            ),
            (
                "short head",
                format!(
                    "sk-lm-{}:{}",
                    synthetic(7, ALPHABET),
                    synthetic(20, ALPHABET)
                ),
            ),
            ("prose", "the sk-lm-prefix: a key format".to_owned()),
        ] {
            assert_eq!(scan(&text).len(), 0, "rule prefix fixture {fixture}");
        }
    }

    // GitLab tokens: legacy `glpat-<20>`/`glrt-<20>`, and the routable form
    // `<prefix><payload>.<version>.<check>` whose dotted tail must go with it.
    // A runner list printed two runner tokens into a transcript in clear
    // (Gitea #70, 2026-10-17).
    #[test]
    fn gitlab_routable_form() {
        for prefix in ["glpat-", "glrt-"] {
            let value = format!(
                "{prefix}t1_{}.01.{}",
                synthetic(27, ALPHABET),
                synthetic(9, ALPHABET)
            );
            positive(
                &format!("runner Token={value} URL=https://gitlab.example"),
                &value,
                Rule::Prefix,
                prefix,
                "runner Token=[REDACTED:prefix] URL=https://gitlab.example",
            );
            positive(
                &format!("ends a sentence {value}."),
                &value,
                Rule::Prefix,
                prefix,
                "ends a sentence [REDACTED:prefix].",
            );
        }
        for (fixture, text) in [
            (
                "glpat prose",
                "the glpat- prefix marks a GitLab PAT".to_owned(),
            ),
            ("glrt prose", "glrt-runner tokens rotate".to_owned()),
            ("glrt short", format!("glrt-{}", synthetic(19, ALPHABET))),
        ] {
            assert_eq!(scan(&text).len(), 0, "rule prefix fixture {fixture}");
        }
    }

    // A file name that merely starts with a GitLab prefix is not a token: cchv's
    // own backup names tripped the rule on 2026-10-21, and every message that
    // quoted them re-tripped it. Real tails are random mixed case; these are
    // lowercase words and numbers joined by hyphens, maybe with an extension.
    // Fixtures are assembled from parts so this source never holds the literal.
    #[test]
    fn gitlab_prefix_file_names_are_not_tokens() {
        let date = "2026".to_owned() + "1019";
        for prefix in ["glpat-", "glrt-"] {
            for tail in [
                format!("redact-{date}-record"),
                format!("redact-{date}-record.txt"),
                format!("redact-{date}-113091590.tsv"),
            ] {
                let text = format!("backup in ~/.config/cchv/backups/{prefix}{tail} (mode 600)");
                assert_eq!(scan(&text).len(), 0, "file name {prefix}{tail}");
            }
        }
    }

    // A placeholder (`XXXX…`) or a same-length mask of a token (letters to
    // `A`/`a`, digits to `9`) is not a token, though it keeps the token's shape:
    // posting such masks on 2026-10-21 created new findings. Real payloads are
    // random, so 16+ characters drawn from three or fewer distinct ones is the tell.
    fn mask(payload: &str) -> String {
        payload
            .chars()
            .map(|c| match c {
                'A'..='Z' => 'A',
                'a'..='z' => 'a',
                '0'..='9' => '9',
                other => other,
            })
            .collect()
    }

    #[test]
    fn placeholders_and_masks_are_not_tokens() {
        for (prefix, len) in PREFIXES {
            if len < 16 {
                continue;
            }
            let real = token(prefix, len);
            for (fixture, text) in [
                ("mask", format!("{prefix}{}", mask(&real[prefix.len()..]))),
                ("placeholder", format!("{prefix}{}", "X".repeat(len))),
            ] {
                assert_eq!(
                    scan(&format!("value {text} here")).len(),
                    0,
                    "{fixture} after {prefix}"
                );
            }
        }
    }

    #[test]
    fn gitlab_hyphenated_tail_with_upper_case_is_still_a_token() {
        for prefix in ["glpat-", "glrt-"] {
            let value = format!("{prefix}aB3d-{}", synthetic(20, ALPHABET));
            positive(
                &format!("token {value} here"),
                &value,
                Rule::Prefix,
                prefix,
                "token [REDACTED:prefix] here",
            );
        }
    }

    // G3, ac/security 2026-10-22: an `assign` value of 32+ chars with all four
    // character classes, or 64+ with three, is `assign-strong`, redacted with a
    // fixed marker (never a same-length mask, which stays secret-shaped).
    fn strong_value() -> String {
        format!("aB3-{}", synthetic(36, ALPHABET))
    }

    fn long_three_class_value() -> String {
        format!(
            "a1-{}",
            synthetic(61, b"abcdefghijklmnopqrstuvwxyz0123456789")
        )
    }

    fn hex_sha() -> String {
        synthetic(40, b"0123456789abcdef")
    }

    #[test]
    fn assign_strong_is_a_rule_id() {
        assert_eq!(Rule::from_id("assign-strong"), Some(Rule::AssignStrong));
        assert!(Rule::ALL.contains(&Rule::AssignStrong));
    }

    #[test]
    fn assign_strong_is_redacted_with_a_fixed_marker() {
        for value in [strong_value(), long_three_class_value()] {
            let text = format!("API_TOKEN={value} next");
            let (out, hits) = redact(&text, &[Rule::AssignStrong]);
            assert_eq!(out, "API_TOKEN=[REDACTED:assign-strong] next");
            assert_eq!(
                hits.iter().map(|h| h.rule).collect::<Vec<_>>(),
                vec![Rule::AssignStrong]
            );
        }
    }

    #[test]
    fn assign_strong_controls_are_untouched() {
        let sha = format!("COMMIT_TOKEN={}", hex_sha());
        let (out, hits) = redact(&sha, &[Rule::AssignStrong]);
        assert_eq!(out, sha, "a 40-char hex digest has 2 classes");
        // Not strong; since 2026-11-01 hex under a key ending in TOKEN is
        // assign-hex-secret (security P2), which only redacts when listed.
        assert_eq!(
            hits.iter().map(|h| h.rule).collect::<Vec<_>>(),
            vec![Rule::AssignHexSecret]
        );
        let short = "TOKEN=abc123 here";
        assert_eq!(redact(short, &[Rule::AssignStrong]).0, short);
    }

    // ac/security 42 (option a', 2026-11-01): from 32 to 63 chars, three
    // classes are strong when the key ENDS in PASSWORD, PASSWD, TOKEN, SECRET
    // or KEY. The leaked relay password was 32 random letters and digits.
    fn alnum32() -> String {
        let v = synthetic(32, ALPHABET);
        assert!(
            v.chars().any(|c| c.is_ascii_lowercase())
                && v.chars().any(|c| c.is_ascii_uppercase())
                && v.chars().any(|c| c.is_ascii_digit()),
            "fixture must hold exactly three classes"
        );
        v
    }

    fn strong_rule(text: &str) -> (String, Vec<Rule>) {
        let (out, hits) = redact(text, &[Rule::AssignStrong]);
        (out, hits.iter().map(|h| h.rule).collect())
    }

    #[test]
    fn three_classes_under_a_word_final_secret_key_are_strong() {
        for key in [
            "NATS_PASSWORD",
            "db_passwd",
            "GITHUB_TOKEN",
            "client_secret",
            "api_key",
            "apiKey",
        ] {
            let text = format!("{key}={} next", alnum32());
            let (out, rules) = strong_rule(&text);
            assert_eq!(out, format!("{key}=[REDACTED:assign-strong] next"), "{key}");
            assert_eq!(rules, vec![Rule::AssignStrong], "{key}");
        }
    }

    #[test]
    fn three_classes_in_json_under_a_camel_case_key_are_strong() {
        let mut v = serde_json::json!({ "apiKey": synthetic(40, ALPHABET) });
        let hits = redact_json(&mut v, &[Rule::AssignStrong]);
        assert_eq!(v["apiKey"], "[REDACTED:assign-strong]");
        assert_eq!(
            hits.iter().map(|h| h.rule).collect::<Vec<_>>(),
            vec![Rule::AssignStrong]
        );
    }

    #[test]
    fn key_word_not_at_the_end_keeps_the_four_class_rule() {
        let text = format!("password_reset_url={} next", synthetic(40, ALPHABET));
        let (out, rules) = strong_rule(&text);
        assert_eq!(out, text);
        assert_eq!(rules, vec![Rule::Assign]);
    }

    #[test]
    fn word_final_key_controls_are_untouched() {
        // A 40-char hex digest has two classes.
        let sha = format!("NATS_PASSWORD={}", hex_sha());
        assert_eq!(
            strong_rule(&sha),
            (sha.clone(), vec![Rule::AssignHexSecret]),
            "not strong; hex under a secret key is assign-hex-secret (flag-only here)"
        );
        // 31 chars is below the band.
        let short = format!("NATS_PASSWORD={} next", synthetic(31, ALPHABET));
        assert_eq!(strong_rule(&short).0, short);
        // Code: a call and a dotted path are expressions, not literals.
        for code in [
            "ACCESS_TOKEN=loadAccessTokenFromKeychainOrRefreshNow2()",
            "ACCESS_TOKEN=config.secrets.signingPrivateKeyForRelease2",
        ] {
            assert_eq!(strong_rule(code).0, code, "{code}");
        }
        // A reference is never strong.
        let reference = "NATS_PASSWORD=${RELAY_PASSWORD_FROM_BAO_V5_ROTATION}x";
        assert_eq!(strong_rule(reference).0, reference);
    }

    #[test]
    fn a_snake_case_identifier_with_a_digit_is_the_accepted_cost() {
        // Three classes (lower, digit, `_`), 34 chars, bare, under a word-final
        // key: redacted. Accepted by security (ac/security 42); pinned so a
        // later change sees it.
        let text = "ACCESS_TOKEN=refresh_access_token_from_cache_v2 next";
        assert_eq!(
            strong_rule(text).0,
            "ACCESS_TOKEN=[REDACTED:assign-strong] next"
        );
    }

    #[test]
    fn selecting_assign_covers_assign_strong() {
        let text = format!("API_TOKEN={} next", strong_value());
        assert_eq!(
            redact(&text, &[Rule::Assign]).0,
            "API_TOKEN=[REDACTED:assign-strong] next"
        );
        assert!(Rule::AssignStrong.selected(&[Rule::Assign]));
        assert!(!Rule::Assign.selected(&[Rule::AssignStrong]));
    }

    #[test]
    fn assign_strong_replaces_a_whole_json_value() {
        let mut strong = serde_json::json!({ "api_key": strong_value() });
        let hits = redact_json(&mut strong, &[Rule::AssignStrong]);
        assert_eq!(strong["api_key"], "[REDACTED:assign-strong]");
        assert!(hits.iter().any(|h| h.rule == Rule::AssignStrong));
        let mut weak = serde_json::json!({ "api_key": hex_sha() });
        let before = weak.clone();
        redact_json(&mut weak, &[Rule::AssignStrong]);
        assert_eq!(weak, before);
    }

    #[test]
    fn bearer_positive() {
        let value = synthetic(
            48,
            b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._~+/=-",
        );
        for header in ["Bearer", "bearer", "BEARER"] {
            positive(
                &format!("Authorization: {header} {value}"),
                &value,
                Rule::Bearer,
                header,
                &format!("Authorization: {header} [REDACTED:bearer]"),
            );
        }
    }

    #[test]
    fn assign_positive() {
        let value = synthetic(24, ALPHABET);
        let fixtures = [
            (
                "env",
                format!("NATS_PASSWORD={value}"),
                "NATS_PASSWORD",
                "NATS_PASSWORD=[REDACTED:assign]",
            ),
            (
                "yaml",
                format!("password: {value}"),
                "password",
                "password: [REDACTED:assign]",
            ),
            (
                "json-text",
                format!(r#"{{"password": "{value}"}}"#),
                "password",
                r#"{"password": "[REDACTED:assign]"}"#,
            ),
            (
                "nats",
                format!("authorization {{ user: x password: {value} }}"),
                "password",
                "authorization { user: x password: [REDACTED:assign] }",
            ),
            (
                "quoted-env",
                format!("export API_KEY = '{value}'"),
                "API_KEY",
                "export API_KEY = '[REDACTED:assign]'",
            ),
            (
                "mixed-case",
                format!("service.Credential = \"{value}\""),
                "service.Credential",
                "service.Credential = \"[REDACTED:assign]\"",
            ),
        ];
        for (fixture, text, key, expected) in fixtures {
            positive(&text, &value, Rule::Assign, fixture, expected);
            check(
                scan(&text)[0].key.as_deref() == Some(key),
                Rule::Assign,
                fixture,
            );
        }
        for key in SECRET_NAMES {
            let text = format!("MY_{key}_VALUE={value}");
            check(scan(&text).len() == 1, Rule::Assign, key);
        }
    }

    #[test]
    fn negative_fixtures() {
        let fixtures = [
            ("input-tokens", r#""input_tokens": 1234"#),
            ("max-tokens", "max_tokens=4096"),
            ("tokenizer", "tokenizer: cl100k_base"),
            ("token-count", "token_count: 17"),
            ("variable", "password: $DB_PASSWORD"),
            ("braced-variable", "password: ${PW}"),
            ("angle-placeholder", "token=<token>"),
            ("long-angle-placeholder", "token=<placeholder>"),
            ("stars", "password: ********"),
            ("xs", "password: xxxxxxxx"),
            ("upper-xs", "password: XXXXXXXX"),
            ("prose", "rotate the password tomorrow"),
            ("marker", "password: [REDACTED:assign]"),
            ("pem-marker", "[REDACTED:pem]"),
            ("prefix-marker", "[REDACTED:prefix]"),
            ("bearer-marker", "Bearer [REDACTED:bearer]"),
            ("quoted-variable", "password: '${DB_PASSWORD}'"),
            ("digits", "password: 12345678901234567890"),
            ("code-call", "let token = generate_token();"),
            ("code-env", "const apiKey = process.env.API_KEY;"),
            ("code-index", "password = request.form['password']"),
            ("code-attr", "self.secret = settings.secret_value"),
            (
                "actions-secret",
                "GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}",
            ),
            (
                "public-pem",
                "-----BEGIN PUBLIC KEY-----\nignored\n-----END PUBLIC KEY-----",
            ),
        ];
        for (fixture, text) in fixtures {
            assert_eq!(scan(text).len(), 0, "rule assign fixture {fixture}");
            let (output, hits) = redact(text, &RULES);
            check(output == text, Rule::Assign, fixture);
            assert_eq!(hits.len(), 0, "rule assign fixture {fixture}");
        }
    }

    #[test]
    fn deny_list_whole_key() {
        let value = synthetic(24, ALPHABET);
        for key in DENIED_KEYS {
            for key in [key.to_owned(), key.to_ascii_uppercase()] {
                let text = format!("{key}: {value}");
                assert_eq!(scan(&text).len(), 0, "rule assign fixture {key}");
                let mut json = serde_json::json!({key.clone(): value});
                assert_eq!(
                    redact_json(&mut json, &RULES).len(),
                    0,
                    "rule assign fixture {key}"
                );
            }
        }
        // Denials apply to the whole key, not a suffix/subsequence.
        check(
            scan(&format!("my_secret_name={value}")).len() == 1,
            Rule::Assign,
            "whole-key",
        );
    }

    #[test]
    fn prefix_and_bearer_length_floors() {
        for (prefix, len) in PREFIXES.into_iter().take(PREFIXES.len() - 1) {
            let value = token(prefix, len - 1);
            assert_eq!(scan(&value).len(), 0, "rule prefix fixture {prefix}");
        }
        let value = synthetic(19, ALPHABET);
        assert_eq!(
            scan(&format!("Bearer {value}")).len(),
            0,
            "rule bearer fixture short"
        );
        let value = synthetic(20, ALPHABET);
        check(
            scan(&format!("Bearer {value}")).len() == 1,
            Rule::Bearer,
            "floor",
        );
    }

    #[test]
    fn assign_guards_and_metadata() {
        for (len, bucket) in [
            (8, "8-15"),
            (15, "8-15"),
            (16, "16-31"),
            (31, "16-31"),
            (32, "32-63"),
            (63, "32-63"),
            (64, "64+"),
        ] {
            let value = synthetic(len, ALPHABET);
            let hits = scan(&format!("password={value}"));
            check(hits.len() == 1, Rule::Assign, bucket);
            check(hits[0].value_len_bucket == bucket, Rule::Assign, bucket);
            no_value(&hits, &value, bucket);
        }
        let short = synthetic(7, ALPHABET);
        assert_eq!(
            scan(&format!("password={short}")).len(),
            0,
            "rule assign fixture short"
        );
        for (alphabet, class, fixture) in [
            (b"abc".as_slice(), 1, "lower"),
            (b"ABC".as_slice(), 2, "upper"),
            (b"!@#".as_slice(), 8, "symbol"),
        ] {
            let value = synthetic(12, alphabet);
            let hits = scan(&format!("password='{value}'"));
            check(
                hits.len() == 1 && hits[0].value_classes == class,
                Rule::Assign,
                fixture,
            );
        }
        let value = format!(
            "{}{}{}{}",
            synthetic(3, b"abc"),
            synthetic(3, b"ABC"),
            synthetic(3, b"123"),
            synthetic(3, b"!@#")
        );
        check(
            scan(&format!("password='{value}'"))[0].value_classes == 15,
            Rule::Assign,
            "all-classes",
        );
        let unicode: String = synthetic(8, b"a").chars().map(|_| 'é').collect();
        let hits = scan(&format!("password='{unicode}'"));
        check(hits[0].value_len_bucket == "8-15", Rule::Assign, "unicode");
    }

    #[test]
    fn redact_json_nested_pairs_and_leaves() {
        let value = synthetic(24, ALPHABET);
        let prefixed = token("ghp_", 36);
        let bearer = synthetic(20, ALPHABET);
        let mut json = serde_json::json!({
            "data": {"data": {"password": value, "NATS_PASSWORD": value}},
            "items": [format!("result {prefixed}"), {"body": format!("Bearer {bearer}")}, {"token": value}],
            "input_tokens": 1234,
            "enabled": true,
            "empty": null,
            "password": {"note": "rotate the password tomorrow"},
        });
        let hits = redact_json(&mut json, &RULES);
        check(hits.len() == 5, Rule::Assign, "nested-json");
        check(
            hits.iter()
                .filter(|hit| hit.key.as_deref() == Some("password"))
                .count()
                == 1,
            Rule::Assign,
            "bao-json",
        );
        no_value(&hits, &value, "nested-json");
        no_value(&hits, &prefixed, "nested-json-prefix");
        no_value(&hits, &bearer, "nested-json-bearer");
        let expected = serde_json::json!({
            "data": {"data": {"password": "[REDACTED:assign]", "NATS_PASSWORD": "[REDACTED:assign]"}},
            "items": ["result [REDACTED:prefix]", {"body": "Bearer [REDACTED:bearer]"}, {"token": "[REDACTED:assign]"}],
            "input_tokens": 1234,
            "enabled": true,
            "empty": null,
            "password": {"note": "rotate the password tomorrow"},
        });
        check(json == expected, Rule::Assign, "nested-json");
        assert_eq!(
            redact_json(&mut json, &RULES).len(),
            0,
            "rule assign fixture json-idempotence"
        );
        check(json == expected, Rule::Assign, "json-idempotence");
    }

    #[test]
    fn json_assignment_guards() {
        for (fixture, value) in [
            ("variable", "$DB_PASSWORD"),
            ("braced-variable", "${LONG_VARIABLE}"),
            ("angle", "<placeholder>"),
            ("stars", "********"),
            ("xs", "xxxxxxxx"),
            ("marker", "[REDACTED:assign]"),
            ("digits", "12345678901234567890"),
        ] {
            let mut json = serde_json::json!({"password": value});
            let expected = json.clone();
            assert_eq!(
                redact_json(&mut json, &RULES).len(),
                0,
                "rule assign fixture {fixture}"
            );
            check(json == expected, Rule::Assign, fixture);
        }
    }

    #[test]
    fn selected_rules_and_overlaps() {
        let value = token("ghp_", 36);
        let text = format!("password=\"Bearer {value}\"");
        let scanned = scan(&text);
        check(scanned.len() == 3, Rule::Assign, "overlap");
        for (rules, expected, fixture) in [
            (&[][..], text.clone(), "flag-only"),
            (
                &[Rule::Prefix][..],
                "password=\"Bearer [REDACTED:prefix]\"".to_owned(),
                "prefix-only",
            ),
            (
                &[Rule::Bearer][..],
                "password=\"Bearer [REDACTED:bearer]\"".to_owned(),
                "bearer-only",
            ),
            // The assigned value (`Bearer <token>`, 47 chars, four classes) is
            // strong-shaped, so `assign` selection replaces it as `assign-strong`.
            (
                &[Rule::Assign][..],
                "password=\"[REDACTED:assign-strong]\"".to_owned(),
                "assign-only",
            ),
            (
                &RULES[..],
                "password=\"[REDACTED:assign-strong]\"".to_owned(),
                "all-rules",
            ),
        ] {
            let (output, hits) = redact(&text, rules);
            check(output == expected && hits == scanned, Rule::Assign, fixture);
            check(redact(&output, rules).0 == output, Rule::Assign, fixture);
            no_value(&hits, &value, fixture);
        }
        let mut json = serde_json::json!({"password": value});
        let hits = redact_json(&mut json, &[Rule::Prefix]);
        check(hits.len() == 2, Rule::Assign, "json-overlap");
        check(
            json["password"] == "[REDACTED:prefix]",
            Rule::Prefix,
            "json-overlap",
        );
    }

    #[test]
    fn adjacent_matches_and_unicode_context() {
        let password = synthetic(24, ALPHABET);
        let prefixed = token("hvs.", 20);
        let text = format!("한글 password='{password}', token='{password}'; {prefixed} 終");
        positive(
            &text,
            &password,
            Rule::Assign,
            "adjacent-unicode",
            "한글 password='[REDACTED:assign]', token='[REDACTED:assign]'; [REDACTED:prefix] 終",
        );
        check(scan(&text).len() == 3, Rule::Assign, "adjacent-unicode");
    }

    #[test]
    fn quoted_values_and_pem_overlap() {
        let value = format!("{}\\\"{}", synthetic(12, ALPHABET), synthetic(12, ALPHABET));
        positive(
            &format!(r#"{{"password":"{value}"}}"#),
            &value,
            Rule::Assign,
            "escaped-quote",
            r#"{"password":"[REDACTED:assign]"}"#,
        );
        let block = pem("RSA");
        let text = format!("PRIVATE_KEY={block}");
        let (output, hits) = redact(&text, &RULES);
        check(
            output == "PRIVATE_KEY=[REDACTED:pem]",
            Rule::Pem,
            "pem-overlap",
        );
        check(
            hits.iter().any(|hit| hit.rule == Rule::Pem),
            Rule::Pem,
            "pem-overlap",
        );
        check(
            redact(&output, &RULES).0 == output,
            Rule::Pem,
            "pem-overlap",
        );
        let invalid = format!(
            "-----BEGIN RSA PRIVATE KEY-----\n{}\n-----END OPENSSH PRIVATE KEY-----",
            synthetic(64, ALPHABET)
        );
        assert_eq!(scan(&invalid).len(), 0, "rule pem fixture mismatched-label");
    }

    #[test]
    #[ignore = "manual 8 MiB synthetic transcript scan; no timing assertion"]
    fn benchmark_scan_8_mib() {
        const SIZE: usize = 8 * 1024 * 1024;
        let line = format!("user: inspect module {}\nassistant: rotate the password tomorrow\ninput_tokens: 1234 max_tokens=4096\n", synthetic(72, ALPHABET));
        let mut text = line.repeat(SIZE.div_ceil(line.len()));
        text.truncate(SIZE);
        // Warm lazy compilation before measuring steady-state transcript scanning.
        assert_eq!(
            scan("ordinary transcript").len(),
            0,
            "rule assign fixture bench-control"
        );
        let start = std::time::Instant::now();
        let hits = scan(std::hint::black_box(&text));
        let elapsed = start.elapsed();
        assert_eq!(hits.len(), 0, "rule assign fixture bench-8-mib");
        println!(
            "8 MiB synthetic transcript scan: {:.3} ms",
            elapsed.as_secs_f64() * 1000.0
        );
        // Positive control: the same instrument must see a synthetic credential.
        text.push_str(&format!("\nNATS_PASSWORD={}\n", synthetic(24, ALPHABET)));
        check(
            scan(&text).len() == 1,
            Rule::Assign,
            "bench-positive-control",
        );
    }

    #[test]
    fn references_are_flagged() {
        let refs = [
            format!("{}{}", "${", "DEPLOY_KEY}"),
            format!("{}{}", "$(", "bao kv get x)"),
            format!("{}{}", "%", "SVC_PASS%"),
            format!("{}{}", "{{", " vault_pass }}"),
            format!("{}{}", "#{", "secret}"),
        ];
        for r in &refs {
            assert!(is_reference(r), "{r} should be a reference");
        }
        for plain in ["aB3-qwertyuiop", "100%", "50% off 20%x", "$HOME"] {
            assert!(!is_reference(plain), "{plain} is not a reference");
        }
    }

    #[test]
    fn placeholders_are_flagged_case_insensitively() {
        let words = [
            "x".repeat(3),
            format!("{}{}", "CHANGE", "ME"),
            format!("my-{}", "Example-1"),
            format!("{}{}", "dum", "my"),
            format!("[{}]", "REDACTED"),
            format!("<{}>", "your token"),
            "*".repeat(3),
        ];
        for w in &words {
            assert!(is_placeholder(w), "{w} should be a placeholder");
        }
        for plain in ["aB3-qwertyuiop", "a<b", "**", "xx-yy"] {
            assert!(!is_placeholder(plain), "{plain} is not a placeholder");
        }
    }

    #[test]
    fn json_values_carry_the_origin() {
        let strong = format!("aB3-{}", "Zq9".repeat(12));
        let line = serde_json::json!({
            "type": "user",
            "content": [
                {"type": "tool_result", "tool_use_id": "call-1",
                 "content": format!("API_{}={strong}", "TOKEN")},
            ],
            "toolUseResult": {"stdout": format!("DB_{}={strong}", "PASSWORD")},
        });
        let hits = json_values(&line);
        assert_eq!(hits.len(), 2);
        for (_, _, origin) in &hits {
            assert_eq!(origin.kind, "tool_result");
            assert_eq!(origin.tool_use_id.as_deref(), Some("call-1"));
        }

        let call = serde_json::json!({"message": {"content": [
            {"type": "text", "text": format!("API_{}={strong}", "TOKEN")},
            {"type": "tool_use", "id": "call-2", "name": "Bash",
             "input": {"command": format!("export API_{}={strong}", "TOKEN")}},
        ]}});
        let kinds: Vec<_> = json_values(&call)
            .into_iter()
            .map(|(_, _, o)| (o.kind, o.tool_use_id))
            .collect();
        assert_eq!(
            kinds,
            vec![("text", None), ("tool_input", Some("call-2".to_owned()))]
        );
    }

    #[test]
    fn a_reference_is_never_assign_strong() {
        let tail = "Z9q8W7e6R5t4Y3u2I1o0P9";
        let reference = format!("API_{}=\"svc-{}{}-{tail}\"", "TOKEN", "${", "DB_PASS}");
        let hits = scan(&reference);
        assert_eq!(hits.len(), 1);
        assert_eq!((hits[0].rule, hits[0].reference), (Rule::Assign, true));
        let (out, _) = redact(&reference, &[Rule::AssignStrong]);
        assert_eq!(out, reference, "assign-strong leaves a reference alone");

        let placeholder = format!("API_{}=\"{}-{tail}-qq\"", "TOKEN", "Example");
        let hits = scan(&placeholder);
        assert_eq!(
            (hits[0].rule, hits[0].placeholder),
            (Rule::AssignStrong, true)
        );
        let (out, _) = redact(&placeholder, &[Rule::AssignStrong]);
        assert!(out.contains("[REDACTED:assign-strong]") && !out.contains(tail));
    }

    // security, cchv#119: four shapes that kept `assign-strong` noisy. Each has
    // a real strong value beside it, which must still be found.
    fn strong_hits(text: &str) -> usize {
        scan(text)
            .iter()
            .filter(|h| h.rule == Rule::AssignStrong)
            .count()
    }

    #[test]
    fn a_rust_path_after_a_secret_key_is_code_but_a_random_value_is_not() {
        let rooted = "program_start_token: crate::auth::token_cache::TokenCache_v2::refresh_all";
        assert_eq!(strong_hits(rooted), 0, "{rooted}");
        let typed = "program_start_token: TokenCacheManager::refresh_all_cached_values_now";
        assert_eq!(strong_hits(typed), 0, "{typed}");
        // Digits in an unrooted path: a candidate again.
        let random = format!(
            "program_start_token: {}::{}",
            synthetic(
                20,
                b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"
            ),
            synthetic(
                20,
                b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"
            ),
        );
        assert!(
            random.chars().any(|c| c.is_ascii_digit()),
            "fixture holds digits"
        );
        assert_eq!(strong_hits(&random), 1, "{random}");
        let real = format!("program_start_token: {}", strong_value());
        assert_eq!(strong_hits(&real), 1);
    }

    #[test]
    fn an_escaped_dollar_reference_is_a_reference_not_a_strong_value() {
        let tail = synthetic(30, ALPHABET);
        let reference = format!("MY_{}=\\$HOME/{tail}", "TOKEN");
        let hits = scan(&reference);
        assert!(
            hits.iter().all(|h| h.rule != Rule::AssignStrong),
            "{hits:?}"
        );
        assert!(
            hits.iter().any(|h| h.reference),
            "still reported as a reference"
        );
        let real = format!("MY_{}={}", "TOKEN", strong_value());
        assert_eq!(strong_hits(&real), 1);
    }

    #[test]
    fn a_bare_value_ends_at_a_literal_newline_escape() {
        let fixture = format!(
            "let s = \"\\nNATS_{}=p\\nTASKS_BUCKET={}\";",
            "PASSWORD",
            strong_value()
        );
        let hits = scan(&fixture);
        assert!(
            hits.iter()
                .all(|h| h.key.as_deref() != Some("NATS_PASSWORD")),
            "a one-character value before the escape is not a finding"
        );
        // The key after the escape is still read as its own assignment.
        let after = format!("x\\nAPI_{}={}", "TOKEN", strong_value());
        assert_eq!(
            strong_hits(&after),
            1,
            "a real value after the escape is found"
        );
        let plain = format!("NATS_{}={}", "PASSWORD", strong_value());
        let (out, _) = redact(&plain, &[Rule::AssignStrong]);
        assert!(out.contains("[REDACTED:assign-strong]"));
    }

    #[test]
    fn a_dollar_in_the_middle_of_a_value_is_not_an_escaped_reference() {
        // How a real password with a dollar sign is written in a double-quoted
        // shell string (security, cchv#119 B1): still a strong finding.
        let real = format!(
            "export DB_{}={}\\${}",
            "PASSWORD",
            synthetic(20, ALPHABET),
            synthetic(20, ALPHABET)
        );
        assert_eq!(strong_hits(&real), 1, "{real}");
        // At the start, with a name and a non-identifier after it: a reference.
        let reference = format!("MY_{}=\\${{HOME}}/{}", "TOKEN", synthetic(30, ALPHABET));
        assert_eq!(strong_hits(&reference), 0);
        // Start, but no name after the dollar: not a reference.
        let bare = format!("MY_{}=\\$9{}", "TOKEN", synthetic(40, ALPHABET));
        assert_eq!(strong_hits(&bare), 1, "{bare}");
    }

    #[test]
    fn a_literal_escape_inside_a_real_password_does_not_cut_it() {
        // security, cchv#119 B2: a backslash and `n` in the middle of a bare
        // password is part of it; the tail must be redacted with the rest.
        let tail = synthetic(30, ALPHABET);
        let real = format!("API_{}=aB3{}\\n{tail}", "TOKEN", synthetic(10, ALPHABET));
        let (out, _) = redact(&real, &[Rule::AssignStrong]);
        assert!(
            out.contains("[REDACTED:assign-strong]") && !out.contains(&tail),
            "{out}"
        );
    }

    #[test]
    fn a_one_password_reference_is_a_reference_but_op_inside_a_value_is_not() {
        let reference = format!(
            "MY_{}=op://vault/{}/credential",
            "TOKEN",
            synthetic(40, ALPHABET)
        );
        assert_eq!(strong_hits(&reference), 0, "{reference}");
        assert!(scan(&reference).iter().any(|h| h.reference));
        let buried = format!("MY_{}=aB3op://{}", "TOKEN", synthetic(40, ALPHABET));
        assert_eq!(strong_hits(&buried), 1, "{buried}");
    }

    #[test]
    fn a_planted_canary_is_a_placeholder_but_the_word_inside_a_value_is_not() {
        let tail = synthetic(30, ALPHABET);
        for word in ["SENTINEL-", "SENTINEL_", "CANARY-", "CANARY_"] {
            let text = format!("MY_{}={word}{tail}", "SECRET");
            assert_eq!(strong_hits(&text), 0, "{word}");
        }
        // Only at the start: the word buried in a real value hides nothing.
        let buried = format!("MY_{}=aB3-SENTINEL-{}", "SECRET", synthetic(30, ALPHABET));
        assert_eq!(strong_hits(&buried), 1, "{buried}");
        let real = format!("MY_{}={}", "SECRET", strong_value());
        assert_eq!(strong_hits(&real), 1);
    }

    #[test]
    fn field_hits_count_the_flags() {
        let tail = "Z9q8W7e6R5t4Y3u2I1o0P9";
        let mut raw = serde_json::json!({
            "a": format!("API_{}=\"svc-{}{}-{tail}\"", "TOKEN", "${", "DB_PASS}"),
            "b": format!("API_{}=\"{}-{tail}-qq\"", "TOKEN", "Example"),
        });
        let hits = apply_to_message(&mut raw, None, None, &[]);
        let count = |rule: Rule| {
            let h = hits.iter().find(|h| h.rule == rule).expect("rule present");
            (h.hits, h.reference_hits, h.placeholder_hits)
        };
        assert_eq!(count(Rule::Assign), (1, 1, 0));
        assert_eq!(count(Rule::AssignStrong), (1, 0, 1));
    }

    /// Gitea #82: AWS's documentation example key is printed on every AWS docs
    /// page; a random key id of the same shape still fires.
    #[test]
    fn aws_documentation_example_key_is_not_a_finding() {
        let example = ["AKIA", "IOSFODNN7", "EXAMPLE"].concat();
        let text = format!("aws_access_key_id = {example}\nother {}", token("AKIA", 16));
        let hits: Vec<Rule> = scan(&text).into_iter().map(|f| f.rule).collect();
        assert_eq!(hits, vec![Rule::Prefix], "only the random key fires");
        let (out, _) = redact(&format!("key {example} here"), &[Rule::Prefix]);
        assert!(out.contains(&example), "the example is left in place");
    }

    /// security 5211704d: a value that is wholly a bcrypt, argon2 or sha-crypt
    /// hash is a hash, not a credential (assign, assign-strong and pair). The
    /// same hash with anything appended still fires.
    #[test]
    fn password_hashes_are_not_credentials() {
        const CRYPT: &[u8] = b"./ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
        const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let dollar = "$";
        let hashes = [
            ["", "2b", "12", &synthetic(53, CRYPT)].join(dollar),
            [
                "",
                "argon2id",
                "v=19",
                "m=65536,t=3,p=4",
                &synthetic(22, B64),
                &synthetic(43, B64),
            ]
            .join(dollar),
            [
                "",
                "5",
                "rounds=5000",
                &synthetic(16, CRYPT),
                &synthetic(43, CRYPT),
            ]
            .join(dollar),
            ["", "6", &synthetic(16, CRYPT), &synthetic(86, CRYPT)].join(dollar),
        ];
        let pw = ["PASS", "WORD"].concat();
        for hash in &hashes {
            let line = format!("{pw} = \"{hash}\"");
            assert!(
                scan(&line).is_empty(),
                "a bare hash is not a finding: {line}"
            );
            let object = format!("{{\"Name\": \"DB_{pw}\", \"Value\": \"{hash}\"}}");
            assert!(scan(&object).is_empty(), "not a pair either");
            let tampered = format!("{pw} = \"{hash}X9#q\"");
            assert!(
                scan(&tampered)
                    .iter()
                    .any(|f| matches!(f.rule, Rule::Assign | Rule::AssignStrong)),
                "a hash with a tail is no longer a hash: {tampered}"
            );
        }
    }

    /// context 8fb6863f + security 5211704d: a quoted value that starts after a
    /// closed string literal (`) ] } ,`) AND holds a second code signal
    /// (whitespace, or another bracket) is code. A leading `)` alone is not.
    #[test]
    fn code_after_a_closed_string_literal_is_not_a_secret() {
        let pw = ["pass", "word"].concat();
        // The quote after `=` closes the string literal; the capture then runs
        // on to the next quote, the way the real hit did (84 characters).
        let code = format!(
            "    token = next((line[9:] for line in out if line.startswith(\"{pw}=\")), None)\n    \
             return token.strip() if token else fail(\"no token in the helper output\")\n"
        );
        assert!(scan(&code).is_empty(), "the credential-helper parse line");
        let secret = format!(")K{}", synthetic(30, ALPHABET));
        let line = format!("{pw} = \"{secret}\"");
        assert!(
            scan(&line)
                .iter()
                .any(|f| matches!(f.rule, Rule::Assign | Rule::AssignStrong)),
            "a real-shaped secret starting with ) still fires"
        );
        let comma = format!("{pw}: ',{}'", synthetic(24, ALPHABET));
        assert!(
            !scan(&comma).is_empty(),
            "a leading comma alone is not code"
        );
    }

    /// Gitea #82: a PEM header with no body and no END line is not a key.
    #[test]
    fn bare_pem_header_fires_nothing() {
        for label in ["RSA", "OPENSSH", "EC"] {
            let text = format!("Your key file starts with -----BEGIN {label} PRIVATE KEY----- and");
            assert!(scan(&text).is_empty(), "{label}");
        }
    }

    /// Gitea #82: each hit records the content block it sat in.
    #[test]
    fn redact_json_records_where_each_hit_sat() {
        let secret = || token("ghp_", 36);
        let mut line = serde_json::json!({
            "content": [
                { "type": "text", "text": format!("typed {}", secret()) },
                { "type": "tool_result", "tool_use_id": "t1", "content": format!("fetched {}", secret()) },
                { "type": "tool_use", "id": "t2", "input": { "command": format!("run {}", secret()) } },
            ],
            "toolUseResult": { "stdout": format!("out {}", secret()) },
            "summary": format!("loose {}", secret()),
        });
        let mut origins: Vec<&str> = redact_json(&mut line, &[])
            .into_iter()
            .map(|f| f.origin.expect("JSON hits carry an origin"))
            .collect();
        origins.sort_unstable();
        assert_eq!(
            origins,
            ["other", "text", "tool_input", "tool_result", "tool_result"]
        );
        let (_, plain) = redact(&format!("plain {}", secret()), &[]);
        assert_eq!(plain[0].origin, None);
    }

    /// Infra's client keys (2026-10-26): a colon inside the tail no longer ends
    /// the match, so no part of the key is left in clear, and a file name that
    /// starts with the prefix is not a key.
    #[test]
    fn infra_client_keys_are_redacted_whole() {
        for prefix in ["sk-bf-", "sk-mw-", "aiproxy-ws-", "aiproxy-pi-"] {
            let value = format!(
                "{prefix}{}:{}",
                synthetic(20, ALPHABET),
                synthetic(16, ALPHABET)
            );
            let (out, hits) = redact(&format!("key {value} end"), &[Rule::Prefix]);
            assert_eq!(out, "key [REDACTED:prefix] end", "{prefix}");
            assert_eq!(hits.len(), 1, "{prefix}");
            let file = format!("{prefix}rotation-runbook-for-the-new-workstations.md");
            assert!(
                scan(&format!("see {file} here")).is_empty(),
                "{prefix} file name"
            );
        }
    }

    /// ac/security 2026-10-27: a key with a UUID tail whose first segment is
    /// all a-f letters must not pass as a file name.
    #[test]
    fn uuid_tail_is_a_key_not_a_file_name() {
        let uuid = ["deadbeef", "-1c2d", "-4e5f", "-8a9b", "-0c1d2e3f4a5b"].concat();
        for prefix in ["sk-bf-", "aiproxy-ws-", "glpat-"] {
            let key = format!("{prefix}{uuid}");
            assert_eq!(scan(&format!("key {key} end")).len(), 1, "{prefix}");
        }
        let file = "aiproxy-ws-rotation-runbook-for-the-new-workstations.md";
        assert!(scan(&format!("see {file} here")).is_empty());
    }

    /// ac/security 2026-10-27: a PEM block with no key body (a docs page's
    /// `...`) is exempt; the smallest real body (Ed25519, 64) still fires.
    #[test]
    fn pem_without_a_key_body_is_exempt() {
        let block =
            |body: &str| format!("-----BEGIN PRIVATE KEY-----\n{body}\n-----END PRIVATE KEY-----");
        for body in ["...", "<your key here>", "", "MIIEvQ...AgEAAoIBAQ"] {
            assert!(scan(&block(body)).is_empty(), "{body:?}");
        }
        let ed25519 = synthetic(64, ALPHABET);
        let hits: Vec<Rule> = scan(&block(&ed25519)).into_iter().map(|f| f.rule).collect();
        assert_eq!(hits, vec![Rule::Pem]);
    }

    // assign-hex-secret (security P2, 2026-11-01): our own hub and guest tokens
    // are 64 hex, two classes, invisible to assign-strong. Fixtures are built at
    // run time so no literal secret-shaped value sits in the source.
    fn hex(n: usize) -> String {
        synthetic(n, b"0123456789abcdef")
    }

    fn rules_in(text: &str) -> Vec<Rule> {
        scan(text).iter().map(|h| h.rule).collect()
    }

    #[test]
    fn assign_hex_secret_is_a_rule_id_selected_by_assign() {
        assert_eq!(
            Rule::from_id("assign-hex-secret"),
            Some(Rule::AssignHexSecret)
        );
        assert!(Rule::AssignHexSecret.selected(&[Rule::Assign]));
        assert!(!Rule::Assign.selected(&[Rule::AssignHexSecret]));
    }

    #[test]
    fn hex_under_a_word_final_secret_key_is_assign_hex_secret() {
        let cases = [
            format!("hub_token = \"{}\"", hex(64)),
            format!("GITHUB_TOKEN={} next", hex(40)),
            format!("client_secret: {}", hex(32)),
            format!("db_password = {}", hex(48)),
            format!("NATS_PASSWD={}", hex(32)),
            format!("x-api-key: {}", hex(40)),
            format!("api_key = {}", hex(64)),
            format!("bearer = {}", hex(64)),
        ];
        for text in cases {
            assert_eq!(rules_in(&text), vec![Rule::AssignHexSecret], "{text}");
            let (out, _) = redact(&text, &[Rule::AssignHexSecret]);
            assert!(
                out.contains("[REDACTED:assign-hex-secret]"),
                "redacted when listed: {out}"
            );
        }
    }

    #[test]
    fn hex_in_a_json_token_field_is_assign_hex_secret() {
        let mut v = serde_json::json!({ "token": hex(32), "hubToken": hex(64) });
        let hits = redact_json(&mut v, &[Rule::AssignHexSecret]);
        assert_eq!(v["token"], "[REDACTED:assign-hex-secret]");
        assert_eq!(v["hubToken"], "[REDACTED:assign-hex-secret]");
        assert!(hits.iter().all(|h| h.rule == Rule::AssignHexSecret));
        assert_eq!(hits.len(), 2);
    }

    #[test]
    fn hex_is_not_a_secret_without_a_secret_key() {
        let cases = [
            format!("sha256 = {}", hex(64)),
            format!("digest = {}", hex(64)),
            format!("commit = {}", hex(40)),
            format!("checksum: {}", hex(64)),
            format!("color_seed = {}", hex(32)),
            format!("fixed in {} last week", hex(40)),
            format!("token_count = {}", hex(32)),
            format!("password_reset_id = {}", hex(32)),
        ];
        for text in cases {
            assert!(!rules_in(&text).contains(&Rule::AssignHexSecret), "{text}");
        }
    }

    #[test]
    fn short_hex_is_not_assign_hex_secret() {
        let text = format!("hub_token = \"{}\"", hex(31));
        assert!(!rules_in(&text).contains(&Rule::AssignHexSecret));
    }

    #[test]
    fn listing_assign_strong_does_not_redact_hex_secrets() {
        let text = format!("hub_token = \"{}\"", hex(64));
        let (out, _) = redact(&text, &[Rule::AssignStrong]);
        assert_eq!(out, text, "flag-only until assign-hex-secret is listed");
    }

    // security #65 comment 26606: an exact ALL_CAPS placeholder word.
    #[test]
    fn all_caps_placeholder_words_are_not_strong() {
        for word in [
            "GENERATE_A_LONG_RANDOM_SECRET_FOR_M4M",
            "EXAMPLE_TOKEN_VALUE_1234567890_ABCDEFG",
            "YOUR_API_TOKEN_GOES_HERE_1234567890ABC",
            "CHANGE_ME_TO_A_REAL_SECRET_0123456789_X",
        ] {
            let text = format!("token = \"{word}\"");
            let rules = rules_in(&text);
            assert!(!rules.contains(&Rule::AssignStrong), "{word}: {rules:?}");
        }
    }

    #[test]
    fn a_near_miss_of_a_placeholder_word_still_fires() {
        let text = format!("token = \"GENERATE_{}\"", alnum32());
        assert!(rules_in(&text).contains(&Rule::AssignStrong));
    }

    // Proposed for security's veto: the hub's own marker anywhere in a value.
    #[test]
    fn a_value_holding_the_hub_marker_is_a_placeholder() {
        for text in [
            "hub_token = \" | [REDACTED:assign-strong]\"infra\" aspect of the config\"",
            "hub_token = \"[REDACTED:assign-strong]\"a9a99aa99999999999999999999\"",
        ] {
            assert!(!rules_in(text).contains(&Rule::AssignStrong), "{text}");
        }
    }

    // security review fa3c806 (E1-E4).
    #[test]
    fn a_rejected_new_key_form_does_not_hide_an_inner_strong_secret() {
        // E1: `passw_hint` is a new outer candidate whose value is rejected;
        // the inner TOKEN= must still be found and redacted, exactly as before.
        let strong = alnum32();
        for text in [
            format!("passw_hint=TOKEN={strong} next"),
            format!("x-api-key-note: GITHUB_TOKEN={strong} next"),
            format!("bearer_doc=NATS_PASSWORD={strong} next"),
        ] {
            let (out, rules) = strong_rule(&text);
            assert!(
                out.contains("[REDACTED:assign-strong]") && !out.contains(&strong),
                "{text} -> {out}"
            );
            assert_eq!(rules, vec![Rule::AssignStrong], "{text}");
        }
    }

    #[test]
    fn the_new_key_forms_add_nothing_but_hex_secrets() {
        // E4: non-hex values under the new-only key forms are not findings.
        for text in [
            format!("x-api-key: {}", alnum32()),
            "bearer = some-plain-words-not-a-secret".to_owned(),
            format!("db_passw = {}", synthetic(40, b"ghijklmnopqrstuvwxyz")),
        ] {
            assert!(rules_in(&text).is_empty(), "{text}: {:?}", rules_in(&text));
        }
    }

    #[test]
    fn hex_secret_shapes() {
        // E4: PASSW positive, uppercase hex, more than 64 chars, all digits (E3).
        let upper = hex(40).to_ascii_uppercase();
        let digits = synthetic(40, b"0123456789");
        for text in [
            format!("db_passw = {}", hex(32)),
            format!("HUB_TOKEN={upper}"),
            format!("hub_token = \"{}\"", hex(80)),
            format!("hub_token = \"{digits}\""),
        ] {
            assert_eq!(rules_in(&text), vec![Rule::AssignHexSecret], "{text}");
        }
    }

    #[test]
    fn mixed_case_hex_is_strong_not_hex_secret() {
        // E4: three classes in the 32-63 band under a word-final key: strong wins.
        let mixed = format!("aB{}", synthetic(38, b"0123456789abcdefABCDEF"));
        let text = format!("GITHUB_TOKEN={mixed}");
        assert_eq!(rules_in(&text), vec![Rule::AssignStrong]);
    }

    #[test]
    fn hex_secret_redacts_to_the_exact_marker() {
        // E4: exact output.
        let text = format!("hub_token = \"{}\" next", hex(64));
        let (out, _) = redact(&text, &[Rule::AssignHexSecret]);
        assert_eq!(out, "hub_token = \"[REDACTED:assign-hex-secret]\" next");
    }

    #[test]
    fn placeholder_word_edges() {
        // E2: a spaced value is not the exact word, so it still fires.
        let spaced = "token = \" GENERATE_A_LONG_RANDOM_SECRET_FOR_M4M \"";
        assert!(rules_in(spaced).contains(&Rule::AssignStrong), "{spaced}");
        // E4: CHANGE_ME followed by more caps is a placeholder (starts with it);
        // CHANGEME_ (no underscore inside) is not one of the prefixes.
        let ok = "token = \"CHANGE_MEPLEASE_TO_A_REAL_SECRET_0123456789\"";
        assert!(!rules_in(ok).contains(&Rule::AssignStrong), "{ok}");
        let not = "token = \"CHANGEME_TO_A_REAL_SECRET_0123456789_ABCDE\"";
        assert!(rules_in(not).contains(&Rule::AssignStrong), "{not}");
    }

    // Credentials in URL userinfo (`scheme://user:secret@host`): a git credential
    // store line is a bare 40-hex secret that no key name, prefix or bearer word
    // gives away (a Gitea token reached the archive that way, 2026-11-13).
    #[test]
    fn userinfo_is_a_rule_id() {
        assert_eq!(Rule::from_id("userinfo"), Some(Rule::Userinfo));
        assert!(Rule::ALL.contains(&Rule::Userinfo));
        assert_eq!(Rule::Userinfo.id(), "userinfo");
        assert!(!Rule::Assign.eq(&Rule::Userinfo) && !Rule::Userinfo.selected(&[Rule::Assign]));
    }

    #[test]
    fn userinfo_redacts_a_bare_hex_secret_in_a_credential_store_line() {
        let value = hex(40);
        let text = format!("cat ~/.git-credentials\nhttps://ac:{value}@gitea.example.test\n");
        let hits = scan(&text);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].rule, Rule::Userinfo);
        no_value(&hits, &value, "git credential line");
        let (out, found) = redact(&text, &[Rule::Userinfo]);
        assert_eq!(
            out,
            "cat ~/.git-credentials\nhttps://ac:[REDACTED:userinfo]@gitea.example.test\n"
        );
        assert_eq!(found, hits);
        // Idempotent: the marker is not itself a credential.
        let (again, again_hits) = redact(&out, &[Rule::Userinfo]);
        assert_eq!(again, out);
        assert!(again_hits.is_empty(), "{again_hits:?}");
    }

    #[test]
    fn userinfo_flags_without_redacting_when_the_rule_is_not_selected() {
        let value = hex(40);
        let text = format!("https://ac:{value}@gitea.example.test");
        let (out, found) = redact(&text, &[Rule::Pem, Rule::Prefix]);
        assert_eq!(out, text);
        assert_eq!(rules_in(&text), vec![Rule::Userinfo]);
        assert_eq!(found.len(), 1);
    }

    #[test]
    fn userinfo_sees_a_database_url_inside_json_and_a_wrapped_host() {
        let value = synthetic(24, ALPHABET);
        for text in [
            format!(r#"{{"text":"postgres://app:{value}@db.internal:5432/x"}}"#),
            format!("https://ac:{value}@gitea.cat- bluegill.example.test"),
        ] {
            let (out, _) = redact(&text, &[Rule::Userinfo]);
            assert!(!out.contains(&value), "{out}");
            assert!(out.contains("[REDACTED:userinfo]@"), "{out}");
        }
    }

    fn userinfo_hits(text: &str) -> usize {
        scan(text)
            .into_iter()
            .filter(|h| h.rule == Rule::Userinfo)
            .count()
    }

    fn userinfo_redacted(text: &str) -> String {
        redact(text, &[Rule::Userinfo]).0
    }

    #[test]
    fn userinfo_ignores_templates_masks_short_secrets_and_userless_urls() {
        for text in [
            "https://user:pass@example.test/x",
            "https://user:${GITEA_TOKEN}@example.test/x",
            "https://user:$GITEA_TOKEN@example.test/x",
            "https://user:{{ secrets.TOKEN }}@example.test/x",
            "https://user:<password>@example.test/x",
            "https://user:********@example.test/x",
            "https://user:[REDACTED:userinfo]@example.test/x",
            "https://ac:ab12...cd34@example.test/x",
            "https://ac:ab12\u{2026}cd34@example.test/x",
            "ssh://git@example.test:org/repo.git",
            "https://ac@example.test/x",
            "https://first.last@example.test/x",
            "https://example.test:8443/path?a=b@c",
            "https://host/path@name",
            "mailto:someone@example.test",
            "git@example.test:org/repo.git",
        ] {
            assert_eq!(userinfo_hits(text), 0, "{text}");
        }
    }

    // Security row 1: words and shapes that are real passwords in a homelab must
    // not be skipped as placeholders.
    #[test]
    fn userinfo_flags_real_looking_secrets_that_resemble_placeholders() {
        for secret in [
            "R7k*Q2m9Z4v8",
            "xxxQ7m2V8p4",
            "changeme",
            "ChangeMe",
            "password",
            "a.b..c.d.e.f.g.h",
        ] {
            let text = format!("https://user:{secret}@example.test/x");
            assert_eq!(userinfo_hits(&text), 1, "{secret}");
            assert_eq!(
                userinfo_redacted(&text),
                "https://user:[REDACTED:userinfo]@example.test/x",
                "{secret}"
            );
        }
    }

    // Row 2: the last `@` of the authority ends the userinfo.
    #[test]
    fn userinfo_with_a_raw_at_sign_in_the_password_is_redacted_whole() {
        assert_eq!(
            userinfo_redacted("https://u:Ab12Cd34@Ef56Gh78@host"),
            "https://u:[REDACTED:userinfo]@host"
        );
        assert_eq!(
            userinfo_redacted("https://u:abc@Ef56Gh78@host/x"),
            "https://u:[REDACTED:userinfo]@host/x"
        );
        let text = "https://host/path@name";
        assert_eq!(userinfo_redacted(text), text);
    }

    // Row 3: a token in the user position, with or without a password part.
    #[test]
    fn userinfo_sees_a_token_in_the_user_position() {
        let token = hex(40);
        for (text, expected) in [
            (
                format!("https://:{token}@h.example.test"),
                "https://:[REDACTED:userinfo]@h.example.test",
            ),
            (
                format!("https://{token}@h.example.test/org/r.git"),
                "https://[REDACTED:userinfo]@h.example.test/org/r.git",
            ),
        ] {
            assert_eq!(userinfo_hits(&text), 1, "{text}");
            assert_eq!(userinfo_redacted(&text), expected);
        }
        let long = format!("https://{}@h.example.test", hex(64));
        assert_eq!(userinfo_hits(&long), 1);
    }

    // Row 5: a query or fragment ends the authority.
    #[test]
    fn userinfo_stops_at_query_and_fragment() {
        for text in [
            "https://docs.example:8443?contact=help@example.test/",
            "https://docs.example:8443#contact=help@example.test/",
        ] {
            assert_eq!(userinfo_hits(text), 0, "{text}");
            assert_eq!(userinfo_redacted(text), text);
        }
        let secret = synthetic(20, ALPHABET);
        let text = format!("https://u:{secret}@host.example:8443/p?x=1#f");
        assert_eq!(
            userinfo_redacted(&text),
            "https://u:[REDACTED:userinfo]@host.example:8443/p?x=1#f"
        );
    }

    // Row 4, within one text: exact repeats go, a different token with a long
    // shared prefix stays.
    #[test]
    fn userinfo_repeats_in_one_text_are_replaced_and_counted_once() {
        let token = hex(40);
        let other = format!(
            "{}{}",
            &token[..39],
            if token.ends_with('0') { '1' } else { '0' }
        );
        let text = format!("https://ac:{token}@h.example.test then {token} and {other}");
        assert_eq!(userinfo_hits(&text), 1);
        assert_eq!(
            userinfo_redacted(&text),
            format!(
                "https://ac:[REDACTED:userinfo]@h.example.test then [REDACTED:userinfo] and {other}"
            )
        );
    }

    // Row 4, across a message: a bare copy in another leaf and another field.
    #[test]
    fn userinfo_repeats_across_a_message_are_replaced_in_every_field() {
        let token = hex(40);
        let url = format!("https://ac:{token}@h.example.test");
        let mut raw = serde_json::json!({"a": url, "nested": {"b": [format!("bare {token} copy")]}, "key": token.clone()});
        let mut content = serde_json::json!([{"type": "text", "text": format!("again {token}")}]);
        let mut search = format!("{url} and {token}");
        let hits = apply_to_message(
            &mut raw,
            Some(&mut content),
            Some(&mut search),
            &[Rule::Userinfo],
        );
        let stored = format!("{raw}{content}{search}");
        assert!(!stored.contains(&token), "{stored}");
        assert!(stored.contains("[REDACTED:userinfo]"));
        // Only the URL is a finding; its bare repeats are replaced, not counted.
        for field in ["raw", "search_text"] {
            assert!(hits.iter().any(|h| h.field == field), "{field}: {hits:?}");
        }
        assert!(hits.iter().all(|h| h.hits == 1), "{hits:?}");
        // Flag-only leaves everything in place.
        let mut raw_flag = serde_json::json!({"a": url});
        apply_to_message(&mut raw_flag, None, None, &[]);
        assert_eq!(raw_flag, serde_json::json!({"a": url}));
    }

    // Row 6: the scan stays linear on hostile and on credential-heavy text.
    #[test]
    fn userinfo_scan_stays_fast_on_hostile_text() {
        let secret = synthetic(24, ALPHABET);
        let mut text = String::new();
        while text.len() < 512 * 1024 {
            text.push_str(&format!("see https://u:{secret}@h.example.test/x ok\n"));
            text.push_str("a://a://a://a://a://a://b://");
            text.push_str(&"x".repeat(2000));
            text.push('\n');
        }
        let start = std::time::Instant::now();
        let hits = userinfo_hits(&text);
        assert!(hits > 100, "{hits}");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(20),
            "scan took {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn userinfo_and_prefix_share_one_value_without_leaking_it() {
        let value = token("ghp_", 36);
        let text = format!("https://ac:{value}@github.example.test/org/repo.git");
        let rules = [Rule::Prefix, Rule::Userinfo];
        let (out, found) = redact(&text, &rules);
        assert!(!out.contains(&value), "{out}");
        let kinds: Vec<_> = found.iter().map(|f| f.rule).collect();
        assert!(
            kinds.contains(&Rule::Prefix) && kinds.contains(&Rule::Userinfo),
            "{kinds:?}"
        );
        no_value(&found, &value, "prefix and userinfo");
    }

    const LITERAL: &str = "synthetic-literal-value-0001";

    #[test]
    fn literal_values_are_validated_before_they_are_kept() {
        assert!(set_literals(vec![]).is_err());
        assert!(set_literals(vec!["short".to_owned()]).is_err());
        assert!(set_literals(vec![LITERAL.to_owned(), "x".repeat(15)]).is_err());
    }

    #[test]
    fn literal_rule_finds_every_occurrence_by_value_and_never_by_ingest() {
        // Without values the rule is inert, in every text.
        let text = format!("a {LITERAL} b\n{{\"k\":\"{LITERAL}\"}}");
        let (out, found) = redact(&text, &[Rule::Literal]);
        if LITERALS.get().is_none() {
            assert_eq!(out, text);
            assert!(found.is_empty());
        }
        let _ = set_literals(vec![LITERAL.to_owned()]);
        let (out, found) = redact(&text, &[Rule::Literal]);
        assert!(!out.contains(LITERAL), "{out}");
        assert_eq!(out.matches("[REDACTED:literal]").count(), 2, "{out}");
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(|f| f.rule == Rule::Literal));
        no_value(&found, LITERAL, "literal");
        let mut json = serde_json::json!({"a": [format!("x {LITERAL}")], "b": LITERAL});
        let hits = redact_json(&mut json, &[Rule::Literal]);
        assert_eq!(hits.len(), 2);
        assert!(!json.to_string().contains(LITERAL));
        // Not selected: flagged, not replaced.
        let (out, found) = redact(&text, &[]);
        assert_eq!(out, text);
        assert_eq!(found.len(), 2);
        assert!(!Rule::ALL.contains(&Rule::Literal));
        assert_eq!(Rule::from_id("literal"), Some(Rule::Literal));
    }

    #[test]
    fn a_messaging_token_variable_is_found_by_name() {
        let value = token("", 40);
        for text in [
            format!("CLAUDE_CODE_MESSAGING_TOKEN={value}"),
            format!("{{\"CLAUDE_CODE_MESSAGING_TOKEN\": \"{value}\"}}"),
            format!("export CLAUDE_CODE_MESSAGING_TOKEN='{value}'"),
        ] {
            let (out, found) = redact(&text, &[Rule::Assign]);
            assert!(!out.contains(&value), "{out}");
            assert!(
                found
                    .iter()
                    .any(|f| matches!(f.rule, Rule::Assign | Rule::AssignStrong)),
                "{text}: {found:?}"
            );
        }
    }

    #[test]
    fn userinfo_prefix_secrets_leave_no_tail_and_short_words_stay_put() {
        // A secret that is a prefix of another one.
        let long = format!("{}Zq", "abcdefgh1234");
        let short = "abcdefgh1234".to_owned();
        let mut raw = serde_json::json!({
            "a": format!("https://u:{short}@h.example.test and https://v:{long}@h.example.test"),
            "b": format!("bare {long}"),
        });
        apply_to_message(&mut raw, None, None, &[Rule::Userinfo]);
        let stored = raw.to_string();
        assert!(!stored.contains("Zq"), "{stored}");
        // A short one-class word is replaced only where it is the password.
        let mut raw = serde_json::json!({
            "u": "postgres://postgres:postgres@db.example.test/x",
            "cwd": "/srv/postgres",
            "note": "the postgres server",
        });
        apply_to_message(&mut raw, None, None, &[Rule::Userinfo]);
        assert_eq!(raw["cwd"], "/srv/postgres", "{raw}");
        assert_eq!(raw["note"], "the postgres server", "{raw}");
        assert!(
            raw["u"].as_str().unwrap().contains("[REDACTED:userinfo]"),
            "{raw}"
        );
    }

    #[test]
    fn userinfo_structural_fields_are_never_rewritten_by_a_repeat() {
        let token = hex(40);
        let mut raw = serde_json::json!({
            "a": format!("https://ac:{token}@h.example.test"),
            "cwd": format!("/x/{token}"),
            "id": token.clone(),
            "text": format!("bare {token}"),
        });
        apply_to_message(&mut raw, None, None, &[Rule::Userinfo]);
        assert_eq!(raw["cwd"], format!("/x/{token}"));
        assert_eq!(raw["id"], token.as_str());
        assert!(!raw["text"].as_str().unwrap().contains(&token));
    }

    #[test]
    fn userinfo_repeated_urls_stay_linear_and_are_each_counted() {
        let secret = synthetic(24, ALPHABET);
        let text = format!("see https://u:{secret}@h.example.test/x ok\n").repeat(20_000);
        let start = std::time::Instant::now();
        let hits = userinfo_hits(&text);
        assert_eq!(hits, 20_000);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(3),
            "{:?}",
            start.elapsed()
        );
    }
}
