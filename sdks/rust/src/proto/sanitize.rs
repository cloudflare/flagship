//! Pure error and log sanitization helpers.
//!
//! Ensures untrusted server responses, URLs, headers, and error messages can
//! never leak secrets (bearer tokens, single-use SSE tickets, query secrets,
//! embedded URL credentials) or inject terminal/log control characters.

use url::Url;

use super::types::MAX_ERROR_BODY_BYTES;

/// Default maximum byte length for sanitized error and diagnostic strings.
pub const DEFAULT_MAX_SANITIZED_LEN: usize = 512;

/// Replacement token emitted for redacted credentials and secrets.
pub const REDACTED: &str = "[REDACTED]";

const TRUNCATION_MARKER: &str = "…";

const SENSITIVE_KV_SUFFIX_KEYS: &[&str] = &[
    "ticket",
    "token",
    "secret",
    "password",
    "passwd",
    "authorization",
    "auth",
    "credentials",
    "credential",
    "apikey",
    "api_key",
    "api-key",
    "auth_key",
    "auth-key",
    "secret_key",
    "secret-key",
    "private_key",
    "private-key",
    "access_key",
    "access-key",
    "signature",
    "sig",
    "jwt",
    "session",
    "cookie",
];

const SENSITIVE_EXACT_KV_KEYS: &[&str] = &["key"];

const SENSITIVE_HEADER_PREFIXES: &[&str] = &[
    "proxy-authorization:",
    "authorization:",
    "x-auth-key:",
    "x-api-key:",
    "set-cookie:",
    "cookie:",
];

/// Sanitizes arbitrary untrusted text for safe inclusion in logs and error messages.
///
/// Operations performed in order:
/// 1. Strips ANSI CSI/OSC escape sequences.
/// 2. Redacts embedded URL credentials (`scheme://user:pass@host`).
/// 3. Redacts sensitive JSON field values (strings, numbers, booleans, `null`,
///    arrays, and objects: `"token":"..."`, `"token":12345`, `"secret":true`,
///    `"ticket":"..."`, `"client_secret":"..."`, etc.).
/// 4. Redacts sensitive query/key-value parameter values (`?ticket=...`,
///    `&client_secret=...`, `&refresh_token=...`, `&x_api_key=...`, etc.).
/// 5. Redacts `Bearer`, `Basic`, and sensitive HTTP header values (`Authorization:`,
///    `Proxy-Authorization:`, `X-Auth-Key:`, `X-Api-Key:`, `Cookie:`).
/// 6. Escapes control characters (`\r`, `\n`, `\0`, `ESC`, etc.) and invisible/bidi
///    Unicode format characters so log-line injection and visual spoofing are impossible.
/// 7. Truncates cleanly on a character/escape boundary to at most `max_bytes` UTF-8 bytes.
#[must_use]
pub fn sanitize_text(input: &str, max_bytes: usize) -> String {
    if max_bytes == 0 || input.is_empty() {
        return String::new();
    }

    let stripped = strip_ansi_escapes(input);
    let no_userinfo = redact_url_userinfo(&stripped);
    let no_json_secrets = redact_sensitive_json_fields(&no_userinfo);
    let no_query_secrets = redact_sensitive_query_params(&no_json_secrets);
    let no_auth_tokens = redact_auth_schemes(&no_query_secrets);

    escape_and_truncate(&no_auth_tokens, max_bytes)
}

/// Sanitizes an error message using [`DEFAULT_MAX_SANITIZED_LEN`].
#[must_use]
pub fn sanitize_error_message(input: &str) -> String {
    sanitize_text(input, DEFAULT_MAX_SANITIZED_LEN)
}

/// Formats a [`Url`] safely for logs by removing credentials, redacting query
/// parameter values, and dropping fragments.
#[must_use]
pub fn sanitize_url(url: &Url) -> String {
    let mut sanitized = url.clone();
    let _ = sanitized.set_username("");
    let _ = sanitized.set_password(None);
    sanitized.set_fragment(None);

    let has_query = sanitized.query().is_some();
    if has_query {
        let keys: Vec<String> = sanitized
            .query_pairs()
            .map(|(k, _)| k.into_owned())
            .collect();
        sanitized.set_query(None);
        let mut base = sanitized.to_string();
        if !keys.is_empty() {
            base.push('?');
            for (idx, key) in keys.iter().enumerate() {
                if idx > 0 {
                    base.push('&');
                }
                base.push_str(&escape_and_truncate(key, 64));
                base.push('=');
                base.push_str(REDACTED);
            }
        }
        return escape_and_truncate(&base, DEFAULT_MAX_SANITIZED_LEN);
    }

    escape_and_truncate(sanitized.as_str(), DEFAULT_MAX_SANITIZED_LEN)
}

/// Parses `input` as a URL and sanitizes it via [`sanitize_url`], falling back
/// to [`sanitize_error_message`] if `input` is not a valid absolute URL.
#[must_use]
pub fn sanitize_url_str(input: &str) -> String {
    Url::parse(input).map_or_else(
        |_| sanitize_error_message(input),
        |parsed| sanitize_url(&parsed),
    )
}

/// Extracts and sanitizes a diagnostic message from an untrusted HTTP error body.
///
/// Inspects at most [`MAX_ERROR_BODY_BYTES`] bytes and checks standard Flagship
/// and OFREP JSON error fields (`errorDetails`, `errorMessage`, `error`,
/// `errors[0].message`) before falling back to trimmed lossy UTF-8 text.
#[must_use]
pub fn sanitize_error_body(body: &[u8]) -> Option<String> {
    let bounded = body.get(..MAX_ERROR_BODY_BYTES).unwrap_or(body);
    if bounded.is_empty() {
        return None;
    }

    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(bounded)
        && let Some(raw) = extract_json_error_message(&value)
    {
        let sanitized = sanitize_error_message(&raw);
        if !sanitized.is_empty() {
            return Some(sanitized);
        }
    }

    let lossy = String::from_utf8_lossy(bounded);
    let trimmed = lossy.trim();
    if trimmed.is_empty() {
        return None;
    }
    let sanitized = sanitize_error_message(trimmed);
    (!sanitized.is_empty()).then_some(sanitized)
}

fn extract_json_error_message(value: &serde_json::Value) -> Option<String> {
    let obj = value.as_object()?;
    for field in ["errorDetails", "errorMessage", "error"] {
        if let Some(val) = obj.get(field)
            && let Some(text) = json_value_to_text(val)
        {
            return Some(text);
        }
    }
    obj.get("errors")
        .and_then(serde_json::Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(serde_json::Value::as_object)
        .and_then(|first| first.get("message"))
        .and_then(json_value_to_text)
}

fn json_value_to_text(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::Null => None,
        serde_json::Value::String(s) => (!s.trim().is_empty()).then(|| s.clone()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
            serde_json::to_string(value).ok()
        }
    }
}

fn strip_ansi_escapes(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;

    while let Some(&b) = bytes.get(i) {
        if b == 0x1b {
            match bytes.get(i + 1) {
                // CSI sequence: ESC [ ... final byte 0x40..=0x7E
                Some(b'[') => {
                    i += 2;
                    while let Some(&c) = bytes.get(i) {
                        i += 1;
                        if matches!(c, 0x40..=0x7e) {
                            break;
                        }
                    }
                    continue;
                }
                // OSC sequence: ESC ] ... (BEL or ESC \)
                Some(b']') => {
                    i += 2;
                    while let Some(&c) = bytes.get(i) {
                        if c == 0x07 {
                            i += 1;
                            break;
                        }
                        if c == 0x1b && bytes.get(i + 1) == Some(&b'\\') {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                    continue;
                }
                // 2-byte Fe/Fs escape sequence
                Some(0x40..=0x5f) => {
                    i += 2;
                    continue;
                }
                _ => {
                    // Drop bare ESC byte.
                    i += 1;
                    continue;
                }
            }
        }
        out.push(b);
        i += 1;
    }

    String::from_utf8(out)
        .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned())
}

fn redact_url_userinfo(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(scheme_pos) = rest.find("://") {
        let prefix_end = scheme_pos + 3;
        if let Some((before, after)) = rest.split_at_checked(prefix_end) {
            out.push_str(before);
            // Authority ends at first '/', '?', '#', or whitespace/control.
            let authority_end = after
                .find(|c: char| matches!(c, '/' | '?' | '#') || c.is_whitespace() || c.is_control())
                .unwrap_or(after.len());
            if let Some((authority, tail)) = after.split_at_checked(authority_end) {
                if let Some(at_pos) = authority.rfind('@')
                    && let Some((_, host_part)) = authority.split_at_checked(at_pos + 1)
                {
                    out.push_str(REDACTED);
                    out.push('@');
                    out.push_str(host_part);
                } else {
                    out.push_str(authority);
                }
                rest = tail;
            } else {
                rest = after;
            }
        } else {
            break;
        }
    }

    out.push_str(rest);
    out
}

fn redact_sensitive_json_fields(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        let Some(slice) = input.get(i..) else {
            break;
        };

        if bytes.get(i) == Some(&b'"')
            && let Some((key_end, key_str)) = parse_quoted_segment(input, i)
            && is_sensitive_json_key(key_str)
        {
            // Look ahead past optional whitespace, ':', optional whitespace, and opening '"'.
            let mut cursor = key_end;
            while matches!(bytes.get(cursor), Some(b' ' | b'\t' | b'\r' | b'\n')) {
                cursor += 1;
            }
            if bytes.get(cursor) == Some(&b':') {
                cursor += 1;
                while matches!(bytes.get(cursor), Some(b' ' | b'\t' | b'\r' | b'\n')) {
                    cursor += 1;
                }
                if let Some(val_end) = parse_json_value_end(input, cursor)
                    && let Some(prefix) = input.get(i..cursor)
                {
                    out.push_str(prefix);
                    out.push('"');
                    out.push_str(REDACTED);
                    out.push('"');
                    i = val_end;
                    continue;
                }
            }
        }

        if let Some(ch) = slice.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    out
}

/// Parses a JSON value (string, number, boolean, `null`, array, or object)
/// starting at byte index `start`, returning the byte index immediately after
/// the value.
fn parse_json_value_end(input: &str, start: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    let &first = bytes.get(start)?;

    match first {
        b'"' => parse_quoted_segment(input, start).map(|(end, _)| end),
        b'{' | b'[' => parse_balanced_json_container(input, start),
        b'-' | b'0'..=b'9' => {
            let mut end = start;
            if bytes.get(end) == Some(&b'-') {
                end += 1;
            }
            let mut saw_digit = false;
            while let Some(&b) = bytes.get(end) {
                if b.is_ascii_digit() {
                    saw_digit = true;
                    end += 1;
                } else if matches!(b, b'.' | b'e' | b'E' | b'+' | b'-') {
                    end += 1;
                } else {
                    break;
                }
            }
            if saw_digit && is_json_value_boundary(bytes.get(end).copied()) {
                Some(end)
            } else {
                None
            }
        }
        _ => {
            for literal in ["true", "false", "null"] {
                let end = start + literal.len();
                if input.get(start..end) == Some(literal)
                    && is_json_value_boundary(bytes.get(end).copied())
                {
                    return Some(end);
                }
            }
            None
        }
    }
}

fn parse_balanced_json_container(input: &str, start: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut depth: usize = 0;
    let mut i = start;

    while let Some(&b) = bytes.get(i) {
        match b {
            b'"' => {
                let (next_i, _) = parse_quoted_segment(input, i)?;
                i = next_i;
                continue;
            }
            b'{' | b'[' => {
                depth = depth.checked_add(1)?;
            }
            b'}' | b']' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
        i += 1;
    }

    None
}

const fn is_json_value_boundary(next: Option<u8>) -> bool {
    match next {
        None => true,
        Some(b) => matches!(b, b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n'),
    }
}

/// Parses a double-quoted JSON-like string starting at byte index `quote_start`.
/// Returns `(byte_index_after_closing_quote, inner_slice)`.
fn parse_quoted_segment(input: &str, quote_start: usize) -> Option<(usize, &str)> {
    let bytes = input.as_bytes();
    if bytes.get(quote_start) != Some(&b'"') {
        return None;
    }
    let mut i = quote_start + 1;
    while let Some(&b) = bytes.get(i) {
        if b == b'\\' {
            i = i.saturating_add(2);
            continue;
        }
        if b == b'"' {
            let inner = input.get(quote_start + 1..i)?;
            return Some((i + 1, inner));
        }
        i += 1;
    }
    None
}

fn is_sensitive_json_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    for &sensitive in SENSITIVE_KV_SUFFIX_KEYS {
        let slen = sensitive.len();
        if bytes.len() == slen && bytes.eq_ignore_ascii_case(sensitive.as_bytes()) {
            return true;
        }
        if bytes.len() > slen
            && let Some(prefix_end) = bytes.len().checked_sub(slen)
            && matches!(bytes.get(prefix_end.saturating_sub(1)), Some(b'_' | b'-'))
            && bytes
                .get(prefix_end..)
                .is_some_and(|tail| tail.eq_ignore_ascii_case(sensitive.as_bytes()))
        {
            return true;
        }
    }
    false
}

fn redact_sensitive_query_params(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        let Some(slice) = input.get(i..) else {
            break;
        };

        let prev = i.checked_sub(1).and_then(|idx| bytes.get(idx).copied());
        // Treat '_' and '-' as word separators so `client_secret=`, `refresh_token=`,
        // `id_token=`, `x_api_key=`, `x-api-key=` are all matched.
        let at_segment_boundary = prev.is_none_or(|b| !b.is_ascii_alphanumeric());
        let at_strict_boundary =
            prev.is_none_or(|b| !b.is_ascii_alphanumeric() && b != b'_' && b != b'-');

        if at_segment_boundary
            && let Some(key_len) = matching_sensitive_query_key(slice, at_strict_boundary)
            && let Some(key_and_eq) = slice.get(..key_len + 1)
        {
            out.push_str(key_and_eq);
            out.push_str(REDACTED);
            i += key_len + 1;
            // Skip raw parameter value until delimiter.
            while let Some(&b) = bytes.get(i) {
                if is_value_delimiter(b) {
                    break;
                }
                i += 1;
            }
            continue;
        }

        if let Some(ch) = slice.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    out
}

fn matching_sensitive_query_key(slice: &str, at_strict_boundary: bool) -> Option<usize> {
    let bytes = slice.as_bytes();
    for &key in SENSITIVE_KV_SUFFIX_KEYS {
        let len = key.len();
        if let Some(prefix) = bytes.get(..len)
            && prefix.eq_ignore_ascii_case(key.as_bytes())
            && bytes.get(len) == Some(&b'=')
        {
            return Some(len);
        }
    }
    if at_strict_boundary {
        for &key in SENSITIVE_EXACT_KV_KEYS {
            let len = key.len();
            if let Some(prefix) = bytes.get(..len)
                && prefix.eq_ignore_ascii_case(key.as_bytes())
                && bytes.get(len) == Some(&b'=')
            {
                return Some(len);
            }
        }
    }
    None
}

fn redact_auth_schemes(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        let Some(slice) = input.get(i..) else {
            break;
        };

        let at_boundary = i == 0
            || bytes
                .get(i.saturating_sub(1))
                .is_some_and(|&prev| !prev.is_ascii_alphanumeric() && prev != b'_' && prev != b'-');

        if at_boundary {
            // Check sensitive HTTP header patterns first (`Authorization:`, `X-Auth-Key:`, etc.).
            if let Some(header_len) = matching_sensitive_header_prefix(slice) {
                if let Some(orig) = slice.get(..header_len) {
                    out.push_str(orig);
                }
                i += header_len;
                // Preserve spaces/tabs after colon.
                while let Some(&b) = bytes.get(i) {
                    if b == b' ' || b == b'\t' {
                        out.push(char::from(b));
                        i += 1;
                    } else {
                        break;
                    }
                }
                // Consume until newline/semicolon/comma/end.
                let mut consumed_any = false;
                while let Some(&b) = bytes.get(i) {
                    if matches!(b, b'\r' | b'\n' | b';' | b',') {
                        break;
                    }
                    consumed_any = true;
                    i += 1;
                }
                if consumed_any {
                    out.push_str(REDACTED);
                }
                continue;
            }

            // Check "Bearer <token>" and "Basic <token>".
            // Intentionally excludes bare English word "token " so diagnostic text
            // such as "invalid token provided" is preserved verbatim.
            if let Some(scheme_len) = matching_auth_scheme(slice) {
                if let Some(scheme_text) = slice.get(..scheme_len) {
                    out.push_str(scheme_text);
                }
                i += scheme_len;
                // Consume at least one horizontal space.
                while let Some(&b) = bytes.get(i) {
                    if b == b' ' || b == b'\t' {
                        out.push(char::from(b));
                        i += 1;
                    } else {
                        break;
                    }
                }
                let mut consumed_token = false;
                while let Some(&b) = bytes.get(i) {
                    if is_token_delimiter(b) {
                        break;
                    }
                    consumed_token = true;
                    i += 1;
                }
                if consumed_token {
                    out.push_str(REDACTED);
                }
                continue;
            }
        }

        if let Some(ch) = slice.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    out
}

fn matching_sensitive_header_prefix(slice: &str) -> Option<usize> {
    let bytes = slice.as_bytes();
    for &header in SENSITIVE_HEADER_PREFIXES {
        let len = header.len();
        if let Some(prefix) = bytes.get(..len)
            && prefix.eq_ignore_ascii_case(header.as_bytes())
        {
            return Some(len);
        }
    }
    None
}

fn matching_auth_scheme(slice: &str) -> Option<usize> {
    const SCHEMES: &[&str] = &["bearer", "basic"];
    let bytes = slice.as_bytes();
    for &scheme in SCHEMES {
        let len = scheme.len();
        if let Some(prefix) = bytes.get(..len)
            && prefix.eq_ignore_ascii_case(scheme.as_bytes())
            && matches!(bytes.get(len), Some(b' ' | b'\t'))
        {
            return Some(len);
        }
    }
    None
}

const fn is_value_delimiter(byte: u8) -> bool {
    matches!(
        byte,
        b'&' | b'#'
            | b' '
            | b'\t'
            | b'\r'
            | b'\n'
            | b'"'
            | b'\''
            | b')'
            | b']'
            | b'}'
            | b','
            | b';'
            | b'<'
            | b'>'
    )
}

const fn is_token_delimiter(byte: u8) -> bool {
    byte.is_ascii_control()
        || matches!(
            byte,
            b' ' | b'\t' | b'"' | b'\'' | b',' | b';' | b')' | b']' | b'}' | b'<' | b'>'
        )
}

fn escape_and_truncate(input: &str, max_bytes: usize) -> String {
    let mut sanitized = String::with_capacity(input.len().min(max_bytes));
    let mut segment_lengths = Vec::new();
    let mut truncated = false;

    for ch in input.chars() {
        let segment = if should_escape_char(ch) {
            escape_char(ch)
        } else {
            ch.to_string()
        };

        if sanitized.len() + segment.len() > max_bytes {
            truncated = true;
            break;
        }

        segment_lengths.push(segment.len());
        sanitized.push_str(&segment);
    }

    if truncated {
        if max_bytes < TRUNCATION_MARKER.len() {
            return sanitized;
        }
        while sanitized.len() + TRUNCATION_MARKER.len() > max_bytes {
            let Some(seg_len) = segment_lengths.pop() else {
                sanitized.clear();
                break;
            };
            sanitized.truncate(sanitized.len().saturating_sub(seg_len));
        }
        sanitized.push_str(TRUNCATION_MARKER);
    }

    sanitized
}

fn escape_char(ch: char) -> String {
    match ch {
        '\n' => "\\n".to_owned(),
        '\r' => "\\r".to_owned(),
        '\t' => "\\t".to_owned(),
        '\0' => "\\0".to_owned(),
        other => other.escape_unicode().to_string(),
    }
}

fn should_escape_char(ch: char) -> bool {
    ch.is_control()
        || is_format_character(ch)
        || is_non_ascii_separator(ch)
        || is_private_use_or_noncharacter(ch)
}

const fn is_format_character(ch: char) -> bool {
    matches!(
        ch,
        '\u{ad}'
            | '\u{600}'..='\u{605}'
            | '\u{61c}'
            | '\u{6dd}'
            | '\u{70f}'
            | '\u{890}'..='\u{891}'
            | '\u{8e2}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{110bd}'
            | '\u{110cd}'
            | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0001}'
            | '\u{e0020}'..='\u{e007f}'
    )
}

const fn is_non_ascii_separator(ch: char) -> bool {
    matches!(
        ch,
        '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'..='\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
    )
}

const fn is_private_use_or_noncharacter(ch: char) -> bool {
    matches!(
        ch,
        '\u{e000}'..='\u{f8ff}'
            | '\u{f0000}'..='\u{ffffd}'
            | '\u{100000}'..='\u{10fffd}'
            | '\u{fdd0}'..='\u{fdef}'
    ) || (ch as u32) & 0xfffe == 0xfffe
}
