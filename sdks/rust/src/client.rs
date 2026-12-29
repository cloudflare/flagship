//! Native asynchronous Flagship HTTP client.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use open_feature::EvaluationContext;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue, RETRY_AFTER};
use reqwest::{Method, StatusCode, Url};
use serde::Serialize;
use serde_json::Value;

use crate::config::{FlagshipClientOptions, HeaderFactory, TimeoutPolicy};
use crate::context::{NormalizedContext, normalize_context};
use crate::error::{ErrorCode, FlagshipError};
use crate::types::FlagshipEvaluationResponse;

const EVALUATION_BODY_LIMIT: usize = 1024 * 1024;
const ERROR_BODY_LIMIT: usize = 64 * 1024;
const ERROR_MESSAGE_LIMIT: usize = 512;
const SERVER_CODE_LIMIT: usize = 64;

/// An asynchronous client for the Flagship remote-evaluation API.
///
/// Cheap to clone and safe to share between tasks. The header factory is called
/// once per attempt, and the timeout applies to each attempt, not to the whole
/// retry sequence. Dropping the evaluation future cancels in-progress work.
///
/// Network failures, timeouts, and HTTP 408, 425, 429, and 5xx responses are
/// retried; other failures are not. Response bodies are limited to 1 MiB.
///
/// # Examples
///
/// ```no_run
/// use cloudflare_flagship::client::FlagshipClient;
/// use cloudflare_flagship::config::FlagshipClientOptions;
/// use open_feature::EvaluationContext;
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let options = FlagshipClientOptions::builder()
///     .app_id("app-123")
///     .account_id("account-456")
///     .auth_token("secret-token")
///     .build()?;
/// let client = FlagshipClient::new(options);
/// let response = client
///     .evaluate(
///         "dark-mode",
///         &EvaluationContext::default().with_targeting_key("user-123"),
///     )
///     .await?;
///
/// println!("{} = {}", response.flag_key, response.value);
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct FlagshipClient {
    inner: Arc<ClientInner>,
}

struct ClientInner {
    endpoint: Url,
    http_client: reqwest::Client,
    base_headers: HeaderMap,
    header_factory: Option<HeaderFactory>,
    timeout: TimeoutPolicy,
    retries: u32,
    retry_delay: Duration,
}

impl FlagshipClient {
    /// Constructs a client from validated options.
    #[must_use]
    pub fn new(options: FlagshipClientOptions) -> Self {
        let endpoint = options.evaluation_url().clone();
        let mut base_headers = HeaderMap::new();
        if let Some(bearer) = options.bearer_header() {
            base_headers.insert(AUTHORIZATION, bearer.clone());
        }
        merge_headers(&mut base_headers, options.static_headers());
        let http_client = options.http_client().clone();
        let header_factory = options.header_factory().cloned();
        let timeout = options.timeout();
        let retries = options.retries();
        let retry_delay = options.retry_delay();
        drop(options);

        Self {
            inner: Arc::new(ClientInner {
                endpoint,
                http_client,
                base_headers,
                header_factory,
                timeout,
                retries,
                retry_delay,
            }),
        }
    }

    /// Returns the resolved evaluation endpoint without a request query.
    #[must_use]
    pub fn endpoint(&self) -> &str {
        self.inner.endpoint.as_str()
    }

    /// Returns the configured number of attempts after the initial attempt.
    #[must_use]
    pub fn retries(&self) -> u32 {
        self.inner.retries
    }

    /// Returns the configured fixed delay between retry attempts.
    #[must_use]
    pub fn retry_delay(&self) -> Duration {
        self.inner.retry_delay
    }

    /// Evaluates `flag_key` using an `OpenFeature` evaluation context.
    ///
    /// Primitive-only contexts are sent as a GET query; contexts with nulls,
    /// arrays, or objects as a JSON POST. `flag_key` overrides any `flagKey` in
    /// the context.
    ///
    /// # Errors
    ///
    /// Returns [`FlagshipError`] if context conversion, headers, transport,
    /// the HTTP status, or response parsing fails.
    ///
    /// # Panics
    ///
    /// Panics outside a Tokio runtime with I/O enabled, or without the time
    /// driver when a timeout or non-zero retry delay is configured.
    pub async fn evaluate(
        &self,
        flag_key: &str,
        context: &EvaluationContext,
    ) -> Result<FlagshipEvaluationResponse, FlagshipError> {
        let context = normalize_context(context)?;

        self.evaluate_normalized(flag_key, &context).await
    }

    pub(crate) async fn evaluate_normalized(
        &self,
        flag_key: &str,
        context: &NormalizedContext,
    ) -> Result<FlagshipEvaluationResponse, FlagshipError> {
        let request = evaluation_request(&self.inner.endpoint, flag_key, context)?;
        let response = self.send_raw(&request).await?;

        parse_evaluation_response(response.status, &response.body)
    }

    /// Sends `request` with headers, timeout, and retries. Error statuses
    /// (see [`is_error_status`]) become errors.
    pub(crate) async fn send_raw(
        &self,
        request: &RawRequest,
    ) -> Result<RawResponse, FlagshipError> {
        let mut retries_left = self.inner.retries;

        loop {
            match self.execute_attempt(request).await {
                Err(error)
                    if error.is_retryable()
                        && retries_left > 0
                        && !(request.respect_retry_after && error.status() == Some(429)) =>
                {
                    retries_left -= 1;
                    if !self.inner.retry_delay.is_zero() {
                        tokio::time::sleep(self.inner.retry_delay).await;
                    }
                }
                result => return result,
            }
        }
    }

    async fn execute_attempt(&self, request: &RawRequest) -> Result<RawResponse, FlagshipError> {
        let attempt = self.execute_attempt_inner(request);

        match self.inner.timeout {
            TimeoutPolicy::Duration(duration) => tokio::time::timeout(duration, attempt)
                .await
                .map_err(|source| {
                    FlagshipError::new(ErrorCode::TimeoutError, "request timed out")
                        .with_source(source)
                })?,
            TimeoutPolicy::Disabled => attempt.await,
        }
    }

    async fn execute_attempt_inner(
        &self,
        request: &RawRequest,
    ) -> Result<RawResponse, FlagshipError> {
        let headers = self.request_headers(request).await?;
        let mut builder = self
            .inner
            .http_client
            .request(request.method.clone(), request.url.clone())
            .headers(headers);

        if let Some(body) = &request.body {
            builder = builder.body(body.clone());
        }

        let response = builder.send().await.map_err(FlagshipError::from_reqwest)?;
        let response = read_response(response, request.body_limit).await?;

        if is_error_status(response.status) {
            let retry_after = (response.status == StatusCode::TOO_MANY_REQUESTS)
                .then(|| response.headers.get(RETRY_AFTER))
                .flatten()
                .and_then(|value| value.to_str().ok())
                .and_then(|value| parse_retry_after(value, SystemTime::now()));
            return Err(http_error(response.status, &response.body).with_retry_after(retry_after));
        }

        Ok(response)
    }

    /// Opens a server-sent events stream without credentials: stream URLs carry
    /// their own short-lived credentials. The timeout covers only the response head.
    pub(crate) async fn open_stream(&self, url: Url) -> Result<reqwest::Response, FlagshipError> {
        let send = self
            .inner
            .http_client
            .get(url)
            .header(ACCEPT, HeaderValue::from_static("text/event-stream"))
            .send();
        let response = match self.inner.timeout {
            TimeoutPolicy::Duration(duration) => tokio::time::timeout(duration, send)
                .await
                .map_err(|source| {
                    FlagshipError::new(ErrorCode::TimeoutError, "stream connection timed out")
                        .with_source(source)
                })?,
            TimeoutPolicy::Disabled => send.await,
        }
        .map_err(FlagshipError::from_reqwest)?;
        let is_event_stream = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.to_ascii_lowercase().starts_with("text/event-stream"));
        if response.status() != StatusCode::OK || !is_event_stream {
            let status = response.status().as_u16();
            return Err(
                FlagshipError::new(ErrorCode::General, "event stream was not accepted")
                    .with_status(status)
                    .with_retryable(false),
            );
        }

        Ok(response)
    }

    async fn request_headers(&self, request: &RawRequest) -> Result<HeaderMap, FlagshipError> {
        let dynamic = match &self.inner.header_factory {
            Some(factory) => factory.headers().await.map_err(|source| {
                FlagshipError::new(ErrorCode::General, "header factory failed").with_source(source)
            })?,
            None => HeaderMap::new(),
        };

        let mut headers = self.inner.base_headers.clone();
        merge_headers(&mut headers, &dynamic);
        if request.body.is_some() && !headers.contains_key(CONTENT_TYPE) {
            headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        }
        merge_headers(&mut headers, &request.extra_headers);
        mark_sensitive(&mut headers);

        Ok(headers)
    }
}

impl From<FlagshipClientOptions> for FlagshipClient {
    fn from(options: FlagshipClientOptions) -> Self {
        Self::new(options)
    }
}

impl fmt::Debug for FlagshipClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FlagshipClient")
            .field("endpoint", &"<configured>")
            .field("retries", &self.retries())
            .field("retry_delay", &self.retry_delay())
            .field("timeout", &self.inner.timeout)
            .finish_non_exhaustive()
    }
}

fn evaluation_request(
    endpoint: &Url,
    flag_key: &str,
    context: &NormalizedContext,
) -> Result<RawRequest, FlagshipError> {
    if context.requires_post() {
        let body = serde_json::to_vec(&PostBody {
            flag_key,
            context: context.values(),
        })
        .map_err(|source| {
            FlagshipError::new(
                ErrorCode::InvalidContext,
                "failed to serialize evaluation context",
            )
            .with_source(source)
        })?;

        return Ok(RawRequest::new(
            Method::POST,
            endpoint.clone(),
            EVALUATION_BODY_LIMIT,
            HeaderMap::new(),
        )
        .with_body(body));
    }

    let mut url = endpoint.clone();
    url.query_pairs_mut()
        .extend_pairs(context.query_pairs(flag_key)?);

    Ok(RawRequest::new(
        Method::GET,
        url,
        EVALUATION_BODY_LIMIT,
        HeaderMap::new(),
    ))
}

pub(crate) struct RawRequest {
    method: Method,
    url: Url,
    body: Option<Vec<u8>>,
    body_limit: usize,
    extra_headers: HeaderMap,
    respect_retry_after: bool,
}

impl RawRequest {
    pub(crate) fn new(
        method: Method,
        url: Url,
        body_limit: usize,
        extra_headers: HeaderMap,
    ) -> Self {
        Self {
            method,
            url,
            body: None,
            body_limit,
            extra_headers,
            respect_retry_after: false,
        }
    }

    pub(crate) fn with_body(mut self, body: Vec<u8>) -> Self {
        self.body = Some(body);

        self
    }

    /// Returns a `429` to the caller instead of retrying it, so the caller can
    /// wait for its `Retry-After` delay.
    pub(crate) const fn respecting_retry_after(mut self) -> Self {
        self.respect_retry_after = true;

        self
    }
}

impl fmt::Debug for RawRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RawRequest")
            .field("method", &self.method)
            .field("url", &"<redacted>")
            .field("body", &self.body.as_ref().map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

pub(crate) struct RawResponse {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Vec<u8>,
}

impl fmt::Debug for RawResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RawResponse")
            .field("status", &self.status)
            .field("header_count", &self.headers.len())
            .field("body_length", &self.body.len())
            .finish()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PostBody<'a> {
    flag_key: &'a str,
    context: &'a std::collections::BTreeMap<String, Value>,
}

fn merge_headers(destination: &mut HeaderMap, source: &HeaderMap) {
    for name in source.keys() {
        destination.remove(name);
        for value in source.get_all(name) {
            destination.append(name, value.clone());
        }
    }
}

fn mark_sensitive(headers: &mut HeaderMap) {
    for value in headers.values_mut() {
        value.set_sensitive(true);
    }
}

async fn read_response(
    mut response: reqwest::Response,
    success_limit: usize,
) -> Result<RawResponse, FlagshipError> {
    let status = response.status();
    let headers = response.headers().clone();
    let is_error = is_error_status(status);
    let limit = if is_error {
        ERROR_BODY_LIMIT
    } else {
        success_limit
    };

    if !is_error
        && response
            .content_length()
            .is_some_and(|length| usize::try_from(length).map_or(true, |length| length > limit))
    {
        return Err(body_too_large(status, limit));
    }

    let mut body = Vec::with_capacity(
        response
            .content_length()
            .and_then(|length| usize::try_from(length).ok())
            .unwrap_or(0)
            .min(limit),
    );

    loop {
        let chunk = match response.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            // A truncated error body still yields the status-based error.
            Err(_) if is_error => break,
            Err(source) => {
                return Err(FlagshipError::from_reqwest(source).with_status(status.as_u16()));
            }
        };
        let remaining = limit.saturating_sub(body.len());
        if chunk.len() > remaining {
            if is_error {
                body.extend_from_slice(&chunk[..remaining]);
                break;
            }

            return Err(body_too_large(status, limit));
        }

        body.extend_from_slice(&chunk);
    }

    Ok(RawResponse {
        status,
        headers,
        body,
    })
}

fn body_too_large(status: StatusCode, limit: usize) -> FlagshipError {
    FlagshipError::new(
        ErrorCode::ParseError,
        format!("response body exceeded the {limit}-byte safety limit"),
    )
    .with_status(status.as_u16())
    .with_retryable(false)
}

fn parse_evaluation_response(
    status: StatusCode,
    body: &[u8],
) -> Result<FlagshipEvaluationResponse, FlagshipError> {
    serde_json::from_slice(body).map_err(|source| {
        FlagshipError::new(ErrorCode::ParseError, "response JSON could not be parsed")
            .with_status(status.as_u16())
            .with_source(source)
    })
}

/// Parses `Retry-After` as delay seconds or an IMF-fixdate such as
/// `Sun, 06 Nov 1994 08:49:37 GMT`.
pub(crate) fn parse_retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let value = value.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let parts: Vec<&str> = value.split_whitespace().collect();
    let [_, day, month, year, time, "GMT"] = parts.as_slice() else {
        return None;
    };
    let month = i64::try_from(MONTHS.iter().position(|name| name == month)? + 1).ok()?;
    let day: i64 = day.parse().ok()?;
    let year: i64 = year.parse().ok()?;
    let mut clock = time.split(':').map(str::parse::<i64>);
    let (Some(Ok(hour)), Some(Ok(minute)), Some(Ok(second)), None) =
        (clock.next(), clock.next(), clock.next(), clock.next())
    else {
        return None;
    };
    // Days since the Unix epoch for a proleptic Gregorian date.
    let shifted = if month <= 2 { year - 1 } else { year };
    let era = shifted.div_euclid(400);
    let year_of_era = shifted - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    let target = u64::try_from(days * 86_400 + hour * 3_600 + minute * 60 + second).ok()?;
    let now = now.duration_since(UNIX_EPOCH).ok()?.as_secs();

    Some(Duration::from_secs(target.saturating_sub(now)))
}

/// Statuses >= 400 and redirects other than 304 (which the default client
/// does not follow) are errors.
fn is_error_status(status: StatusCode) -> bool {
    status.as_u16() >= 400 || (status.is_redirection() && status != StatusCode::NOT_MODIFIED)
}

const fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 425 | 429 | 500..=599)
}

fn http_error(status: StatusCode, body: &[u8]) -> FlagshipError {
    let code = match status.as_u16() {
        404 => ErrorCode::FlagNotFound,
        400 => ErrorCode::BadRequest,
        _ => ErrorCode::General,
    };
    let details = parse_error_body(body);
    let message = if matches!(code, ErrorCode::FlagNotFound | ErrorCode::BadRequest) {
        details.message.unwrap_or_else(|| status_line(status))
    } else {
        format!("HTTP {}: {}", status.as_u16(), status_text(status))
    };

    // A server-side flag configuration error is deterministic, so don't retry it.
    let (code, retryable) = if details.server_code.as_deref() == Some("PARSE_ERROR") {
        (ErrorCode::ParseError, false)
    } else {
        (code, is_retryable_status(status.as_u16()))
    };
    let mut error = FlagshipError::new(code, message)
        .with_status(status.as_u16())
        .with_retryable(retryable);
    if let Some(server_code) = details.server_code {
        error = error.with_server_code(server_code);
    }

    error
}

#[derive(Default)]
struct ErrorBody {
    message: Option<String>,
    server_code: Option<String>,
}

fn parse_error_body(body: &[u8]) -> ErrorBody {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return ErrorBody {
            message: trimmed_body(body).map(|message| sanitize_message(&message)),
            server_code: None,
        };
    };
    let Value::Object(object) = value else {
        return ErrorBody {
            message: go_style_value(&value).map(|message| sanitize_message(&message)),
            server_code: None,
        };
    };

    let message = object
        .get("errorDetails")
        .and_then(go_style_value)
        .or_else(|| string_field(&object, "errorMessage"))
        .or_else(|| string_field(&object, "error"))
        .or_else(|| first_error_field(&object, "message"))
        .or_else(|| trimmed_body(body))
        .map(|message| sanitize_message(&message));
    let server_code = string_field(&object, "errorCode").and_then(sanitize_server_code);

    ErrorBody {
        message,
        server_code,
    }
}

fn string_field(object: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    object.get(key)?.as_str().map(str::to_owned)
}

fn first_error_field(object: &serde_json::Map<String, Value>, field: &str) -> Option<String> {
    let value = object
        .get("errors")?
        .as_array()?
        .first()?
        .as_object()?
        .get(field)?;

    go_style_value(value)
}

fn go_style_value(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(value) => Some(value.clone()),
        Value::Bool(value) => Some(value.to_string()),
        Value::Number(value) => Some(value.to_string()),
        Value::Array(_) | Value::Object(_) => serde_json::to_string(value).ok(),
    }
}

fn trimmed_body(body: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(body);
    let text = text.trim();

    (!text.is_empty()).then(|| text.to_owned())
}

fn sanitize_message(message: &str) -> String {
    let mut sanitized = String::new();
    let mut segment_lengths = Vec::new();
    let mut truncated = false;

    for character in message.chars() {
        let escaped = if should_escape_message_character(character) {
            character.escape_unicode().to_string()
        } else {
            character.to_string()
        };
        if sanitized.len() + escaped.len() > ERROR_MESSAGE_LIMIT {
            truncated = true;
            break;
        }

        segment_lengths.push(escaped.len());
        sanitized.push_str(&escaped);
    }

    if truncated {
        const MARKER: &str = "…";

        while sanitized.len() + MARKER.len() > ERROR_MESSAGE_LIMIT {
            let Some(segment_length) = segment_lengths.pop() else {
                break;
            };
            sanitized.truncate(sanitized.len() - segment_length);
        }
        sanitized.push_str(MARKER);
    }

    sanitized
}

// Escapes characters that render invisibly or could reorder or spoof text, and
// keeps combining marks visible. `str::escape_debug` is not used because
// whether it escapes combining marks varies between Rust versions.
fn should_escape_message_character(character: char) -> bool {
    character == '\\'
        || character.is_control()
        || is_format_character(character)
        || is_non_ascii_separator(character)
        || is_private_use_or_noncharacter(character)
}

// Unicode general category Cf (format), plus the reserved U+2065.
fn is_format_character(character: char) -> bool {
    matches!(
        character,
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

// Unicode general categories Zs, Zl, and Zp, except the ASCII space.
fn is_non_ascii_separator(character: char) -> bool {
    matches!(
        character,
        '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}'..='\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
    )
}

fn is_private_use_or_noncharacter(character: char) -> bool {
    matches!(
        character,
        '\u{e000}'..='\u{f8ff}' | '\u{f0000}'..='\u{ffffd}' | '\u{100000}'..='\u{10fffd}' | '\u{fdd0}'..='\u{fdef}'
    ) || u32::from(character) & 0xfffe == 0xfffe
}

fn sanitize_server_code(code: String) -> Option<String> {
    if code.is_empty()
        || code.len() > SERVER_CODE_LIMIT
        || !code.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return None;
    }

    Some(code)
}

fn status_text(status: StatusCode) -> String {
    status
        .canonical_reason()
        .map_or_else(|| status.as_u16().to_string(), str::to_owned)
}

fn status_line(status: StatusCode) -> String {
    match status.canonical_reason() {
        Some(reason) => format!("{} {reason}", status.as_u16()),
        None => status.as_u16().to_string(),
    }
}

#[cfg(all(
    test,
    not(all(
        feature = "rustls-no-provider",
        not(any(feature = "rustls", feature = "native-tls"))
    ))
))]
mod tests {
    use std::error::Error as _;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::{self, Receiver};
    use std::thread::JoinHandle;

    use open_feature::{EvaluationContext, EvaluationContextFieldValue};
    use serde_json::json;

    use super::*;
    use crate::config::{FlagshipClientOptionsBuilder, HeaderMap, HeaderValue};

    fn client_builder(endpoint: &str) -> FlagshipClientOptionsBuilder {
        FlagshipClientOptions::builder()
            .endpoint(endpoint)
            .retries(0)
            .disable_timeout()
    }

    fn build_client(builder: FlagshipClientOptionsBuilder) -> FlagshipClient {
        let options = builder.build().expect("test options");

        FlagshipClient::new(options)
    }

    fn local_server(responses: Vec<(u16, Vec<u8>)>) -> (String, Receiver<Vec<u8>>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
        let address = listener.local_addr().expect("local test address");
        let (request_sender, request_receiver) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().expect("accept test request");
                let request = read_request(&mut stream);
                request_sender.send(request).expect("record test request");

                let reason = StatusCode::from_u16(status)
                    .ok()
                    .and_then(|status| status.canonical_reason())
                    .unwrap_or("Test Status");
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body);
            }
        });

        (
            format!("http://{address}/evaluate"),
            request_receiver,
            thread,
        )
    }

    fn stalled_server() -> (String, Receiver<()>, mpsc::Sender<()>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
        let address = listener.local_addr().expect("local test address");
        let (accepted_sender, accepted_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept test request");
            let _request = read_request(&mut stream);
            accepted_sender.send(()).expect("signal accepted request");
            release_receiver.recv().expect("release stalled server");
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 32\r\nConnection: close\r\n\r\n{\"flagKey\":\"flag\",\"value\":true}",
            );
        });

        (
            format!("http://{address}/evaluate"),
            accepted_receiver,
            release_sender,
            thread,
        )
    }

    fn chunked_server(status: u16, chunks: Vec<Vec<u8>>) -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
        let address = listener.local_addr().expect("local test address");
        let thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept test request");
            let _request = read_request(&mut stream);
            let _ = write!(
                stream,
                "HTTP/1.1 {status} Test\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
            );
            for chunk in chunks {
                let _ = write!(stream, "{:x}\r\n", chunk.len());
                let _ = stream.write_all(&chunk);
                let _ = stream.write_all(b"\r\n");
            }
            let _ = stream.write_all(b"0\r\n\r\n");
        });

        (format!("http://{address}/evaluate"), thread)
    }

    fn read_request(stream: &mut std::net::TcpStream) -> Vec<u8> {
        let mut request = Vec::new();
        let mut buffer = [0_u8; 4096];

        loop {
            let count = stream.read(&mut buffer).expect("read test request");
            assert_ne!(count, 0, "request ended before its body was complete");
            request.extend_from_slice(&buffer[..count]);

            let Some(headers_end) = find_bytes(&request, b"\r\n\r\n") else {
                continue;
            };
            let content_length = request_content_length(&request[..headers_end]);
            if request.len() >= headers_end + 4 + content_length {
                return request;
            }
        }
    }

    fn request_content_length(headers: &[u8]) -> usize {
        String::from_utf8_lossy(headers)
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().expect("numeric content length"))
            })
            .unwrap_or(0)
    }

    fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    #[tokio::test]
    async fn primitive_context_uses_get_and_requested_flag_wins() {
        let response = br#"{"flagKey":"requested","value":true}"#.to_vec();
        let (endpoint, requests, server) = local_server(vec![(200, response)]);
        let client = build_client(client_builder(&endpoint));
        let context = EvaluationContext::default()
            .with_targeting_key("user one")
            .with_custom_field("flagKey", "context-flag")
            .with_custom_field("enabled", true);

        let result = client
            .evaluate("requested", &context)
            .await
            .expect("successful evaluation");
        let request =
            String::from_utf8(requests.recv().expect("captured request")).expect("UTF-8 request");
        server.join().expect("test server did not panic");

        assert!(request.starts_with("GET /evaluate?"));
        assert!(request.contains("enabled=true"));
        assert!(request.contains("flagKey=requested"));
        assert!(request.contains("targetingKey=user+one"));
        assert!(!request.contains("context-flag"));
        assert!(!request.to_ascii_lowercase().contains("content-type:"));
        assert!(request.to_ascii_lowercase().contains(&format!(
            "user-agent: cloudflare-flagship-rust/{}\r\n",
            env!("CARGO_PKG_VERSION")
        )));
        assert_eq!(result.variant, "");
        assert_eq!(result.reason, crate::types::EvaluationReason::DEFAULT);
    }

    #[tokio::test]
    async fn structured_context_retries_with_rebuilt_body_and_rotating_headers() {
        let success = br#"{"flagKey":"requested","value":null,"variant":null,"reason":null}"#;
        let (endpoint, requests, server) = local_server(vec![
            (500, br#"{"errorCode":"BUSY"}"#.to_vec()),
            (200, success.to_vec()),
        ]);
        let calls = Arc::new(AtomicUsize::new(0));
        let factory_calls = Arc::clone(&calls);
        let mut static_headers = HeaderMap::new();
        static_headers.insert(AUTHORIZATION, HeaderValue::from_static("Static secret"));
        let builder = client_builder(&endpoint)
            .retries(1)
            .retry_delay(Duration::ZERO)
            .auth_token("bearer-secret")
            .static_headers(static_headers)
            .header_factory(move || {
                let call = factory_calls.fetch_add(1, Ordering::SeqCst) + 1;

                async move {
                    let mut headers = HeaderMap::new();
                    headers.insert(
                        AUTHORIZATION,
                        HeaderValue::from_str(&format!("Dynamic {call}"))?,
                    );

                    Ok(headers)
                }
            });
        let client = build_client(builder);
        let context = EvaluationContext::default()
            .with_custom_field("profile", Arc::new(json!({"plan": "pro"})))
            .with_custom_field("flagKey", "context-flag");

        let result = client
            .evaluate("requested", &context)
            .await
            .expect("retry succeeds");
        let first = String::from_utf8(requests.recv().expect("first request")).expect("UTF-8");
        let second = String::from_utf8(requests.recv().expect("second request")).expect("UTF-8");
        server.join().expect("test server did not panic");

        assert!(first.starts_with("POST /evaluate HTTP/1.1"));
        assert!(
            first
                .to_ascii_lowercase()
                .contains("content-type: application/json")
        );
        assert!(first.contains("authorization: Dynamic 1"));
        assert!(second.contains("authorization: Dynamic 2"));
        assert!(!first.contains("bearer-secret"));
        assert!(!first.contains("Static secret"));
        assert!(first.ends_with(r#"{"flagKey":"requested","context":{"flagKey":"context-flag","profile":{"plan":"pro"}}}"#));
        assert!(second.ends_with(r#"{"flagKey":"requested","context":{"flagKey":"context-flag","profile":{"plan":"pro"}}}"#));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(result.value, Value::Null);
        assert_eq!(result.variant, "");
        assert_eq!(result.reason, crate::types::EvaluationReason::DEFAULT);
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_covers_header_factory() {
        let options = FlagshipClientOptions::builder()
            .endpoint("http://127.0.0.1:1/evaluate")
            .retries(0)
            .timeout(Duration::from_secs(2))
            .header_factory(|| async {
                std::future::pending::<Result<HeaderMap, crate::config::HeaderFactoryError>>().await
            })
            .build()
            .expect("test options");
        let client = FlagshipClient::new(options);

        let error = client
            .evaluate("flag", &EvaluationContext::default())
            .await
            .expect_err("header factory should time out");

        assert_eq!(error.code(), ErrorCode::TimeoutError);
        assert_eq!(error.message(), "request timed out");
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_covers_http_io() {
        let (endpoint, accepted, release, server) = stalled_server();
        let client = build_client(
            FlagshipClientOptions::builder()
                .endpoint(&endpoint)
                .retries(0)
                .timeout(Duration::from_secs(2)),
        );
        let evaluation =
            tokio::spawn(
                async move { client.evaluate("flag", &EvaluationContext::default()).await },
            );

        tokio::task::spawn_blocking(move || accepted.recv())
            .await
            .expect("accept waiter")
            .expect("server accepted request");
        tokio::time::advance(Duration::from_secs(2)).await;
        let error = evaluation
            .await
            .expect("evaluation task")
            .expect_err("HTTP read should time out");
        release.send(()).expect("release server");
        server.join().expect("test server did not panic");

        assert_eq!(error.code(), ErrorCode::TimeoutError);
    }

    #[tokio::test]
    async fn connection_refused_strips_endpoint_from_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("reserve local port");
        let address = listener.local_addr().expect("reserved address");
        drop(listener);
        let endpoint = format!("http://{address}/private/evaluate");
        let targeting_sentinel = "private-targeting-sentinel";
        let options = FlagshipClientOptions::builder()
            .endpoint(&endpoint)
            .retries(0)
            .disable_timeout()
            .build()
            .expect("test options");
        let client = FlagshipClient::new(options);

        let error = client
            .evaluate(
                "flag",
                &EvaluationContext::default().with_targeting_key(targeting_sentinel),
            )
            .await
            .expect_err("unused port should refuse connection");
        let source = error
            .source()
            .and_then(|source| source.downcast_ref::<reqwest::Error>());

        assert_eq!(error.code(), ErrorCode::NetworkError);
        assert!(source.is_some_and(|source| source.url().is_none()));
        assert!(!error.to_string().contains(&endpoint));
        assert!(!error.to_string().contains(targeting_sentinel));
        let debug = format!("{error:?}");
        assert!(!debug.contains(&endpoint));
        assert!(!debug.contains(targeting_sentinel));

        let mut source = error.source();
        while let Some(current) = source {
            let rendered = current.to_string();
            assert!(!rendered.contains(&endpoint));
            assert!(!rendered.contains(targeting_sentinel));
            source = current.source();
        }
    }

    #[tokio::test]
    async fn terminal_http_statuses_do_not_retry() {
        for (status, expected) in [(400, ErrorCode::BadRequest), (404, ErrorCode::FlagNotFound)] {
            let (endpoint, _requests, server) = local_server(vec![(status, b"terminal".to_vec())]);
            let calls = Arc::new(AtomicUsize::new(0));
            let factory_calls = Arc::clone(&calls);
            let client = build_client(
                FlagshipClientOptions::builder()
                    .endpoint(&endpoint)
                    .retries(3)
                    .retry_delay(Duration::ZERO)
                    .disable_timeout()
                    .header_factory(move || {
                        factory_calls.fetch_add(1, Ordering::SeqCst);

                        async { Ok(HeaderMap::new()) }
                    }),
            );

            let error = client
                .evaluate("flag", &EvaluationContext::default())
                .await
                .expect_err("terminal status should fail");
            server.join().expect("test server did not panic");

            assert_eq!(error.code(), expected);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn non_transient_client_errors_do_not_retry_or_expose_bodies() {
        for status in [401, 403, 409, 422] {
            let private_body = br#"{"error":"private authorization details"}"#.to_vec();
            let (endpoint, requests, server) = local_server(vec![(status, private_body)]);
            let client = build_client(
                client_builder(&endpoint)
                    .retries(3)
                    .retry_delay(Duration::ZERO),
            );

            let error = client
                .evaluate("flag", &EvaluationContext::default())
                .await
                .expect_err("client error should fail");
            server.join().expect("test server did not panic");

            assert_eq!(error.code(), ErrorCode::General);
            assert_eq!(error.status(), Some(status));
            assert!(!error.is_retryable());
            assert!(!error.message().contains("private"));
            assert!(!format!("{error:?}").contains("private"));
            assert_eq!(requests.iter().count(), 1);
        }
    }

    #[tokio::test]
    async fn transient_statuses_retry_until_success() {
        for status in [408, 425, 429, 500, 503] {
            let success = br#"{"flagKey":"flag","value":true}"#.to_vec();
            let (endpoint, requests, server) = local_server(vec![
                (status, b"busy".to_vec()),
                (status, b"busy".to_vec()),
                (200, success),
            ]);
            let client = build_client(
                client_builder(&endpoint)
                    .retries(2)
                    .retry_delay(Duration::ZERO),
            );

            let result = client
                .evaluate("flag", &EvaluationContext::default())
                .await
                .expect("transient status should be retried");
            server.join().expect("test server did not panic");

            assert_eq!(result.value, Value::Bool(true));
            assert_eq!(requests.iter().count(), 3);
        }
    }

    #[tokio::test]
    async fn transient_status_is_returned_after_retries_are_exhausted() {
        let (endpoint, requests, server) = local_server(vec![
            (503, Vec::new()),
            (503, Vec::new()),
            (503, Vec::new()),
        ]);
        let client = build_client(
            client_builder(&endpoint)
                .retries(2)
                .retry_delay(Duration::ZERO),
        );

        let error = client
            .evaluate("flag", &EvaluationContext::default())
            .await
            .expect_err("all attempts fail");
        server.join().expect("test server did not panic");

        assert_eq!(error.code(), ErrorCode::General);
        assert_eq!(error.status(), Some(503));
        assert!(error.is_retryable());
        assert_eq!(requests.iter().count(), 3);
    }

    #[tokio::test]
    async fn redirects_are_not_followed() {
        let (endpoint, requests, server) = local_server(vec![(302, Vec::new())]);
        let client = build_client(client_builder(&endpoint).retries(2));

        let error = client
            .evaluate("flag", &EvaluationContext::default())
            .await
            .expect_err("redirect should fail");
        server.join().expect("test server did not panic");

        assert_eq!(error.code(), ErrorCode::General);
        assert_eq!(error.status(), Some(302));
        assert!(!error.is_retryable());
        assert_eq!(requests.iter().count(), 1);
    }

    #[tokio::test]
    async fn truncated_error_body_keeps_status_error() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
        let address = listener.local_addr().expect("local test address");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept test request");
            let _request = read_request(&mut stream);
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 100\r\nConnection: close\r\n\r\npartial",
            );
        });
        let client = build_client(client_builder(&format!("http://{address}/evaluate")).retries(2));

        let error = client
            .evaluate("flag", &EvaluationContext::default())
            .await
            .expect_err("truncated 404 should fail");
        server.join().expect("test server did not panic");

        assert_eq!(error.code(), ErrorCode::FlagNotFound);
        assert_eq!(error.status(), Some(404));
        assert!(!error.is_retryable());
    }

    #[tokio::test]
    async fn nonstandard_status_at_or_above_400_is_an_http_error() {
        let (endpoint, _requests, server) = local_server(vec![(600, b"nonstandard".to_vec())]);
        let client = build_client(client_builder(&endpoint));

        let error = client
            .evaluate("flag", &EvaluationContext::default())
            .await
            .expect_err("600 status should fail");
        server.join().expect("test server did not panic");

        assert_eq!(error.code(), ErrorCode::General);
        assert_eq!(error.status(), Some(600));
    }

    #[tokio::test(start_paused = true)]
    async fn header_factory_failures_retry_once_per_attempt() {
        let calls = Arc::new(AtomicUsize::new(0));
        let factory_calls = Arc::clone(&calls);
        let client = build_client(
            FlagshipClientOptions::builder()
                .endpoint("http://127.0.0.1:1/evaluate")
                .retries(2)
                .retry_delay(Duration::from_secs(3))
                .disable_timeout()
                .header_factory(move || {
                    factory_calls.fetch_add(1, Ordering::SeqCst);

                    async {
                        Err::<HeaderMap, _>(Box::new(std::io::Error::other("factory secret"))
                            as crate::config::HeaderFactoryError)
                    }
                }),
        );

        let start = tokio::time::Instant::now();
        let error = client
            .evaluate("flag", &EvaluationContext::default())
            .await
            .expect_err("factory always fails");

        assert_eq!(error.code(), ErrorCode::General);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(start.elapsed(), Duration::from_secs(6));
        assert!(!format!("{error:?}").contains("factory secret"));
    }

    fn failing_factory_client(
        retries: u32,
        delay: Duration,
        calls: &Arc<AtomicUsize>,
    ) -> FlagshipClient {
        let factory_calls = Arc::clone(calls);

        build_client(
            client_builder("http://127.0.0.1:1/evaluate")
                .retries(retries)
                .retry_delay(delay)
                .header_factory(move || {
                    factory_calls.fetch_add(1, Ordering::SeqCst);

                    async {
                        Err::<HeaderMap, _>(Box::new(std::io::Error::other("unavailable"))
                            as crate::config::HeaderFactoryError)
                    }
                }),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn retry_delay_is_exact_and_dropping_cancels_later_attempts() {
        let calls = Arc::new(AtomicUsize::new(0));
        let client = failing_factory_client(2, Duration::from_secs(5), &calls);
        let task =
            tokio::spawn(
                async move { client.evaluate("flag", &EvaluationContext::default()).await },
            );

        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_secs(5) - Duration::from_nanos(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_nanos(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        task.abort();
        assert!(task.await.expect_err("task cancelled").is_cancelled());
        tokio::time::advance(Duration::from_secs(60)).await;
        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn zero_retry_delay_does_not_require_a_time_driver() {
        let calls = Arc::new(AtomicUsize::new(0));
        let client = failing_factory_client(2, Duration::ZERO, &calls);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime without drivers");

        let error = runtime
            .block_on(client.evaluate("flag", &EvaluationContext::default()))
            .expect_err("factory always fails");

        assert_eq!(error.code(), ErrorCode::General);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn invalid_context_fails_before_headers_or_network() {
        #[derive(Debug)]
        struct Unsupported;

        let calls = Arc::new(AtomicUsize::new(0));
        let factory_calls = Arc::clone(&calls);
        let client = build_client(
            FlagshipClientOptions::builder()
                .endpoint("http://127.0.0.1:1/evaluate")
                .retries(3)
                .disable_timeout()
                .header_factory(move || {
                    factory_calls.fetch_add(1, Ordering::SeqCst);

                    async { Ok(HeaderMap::new()) }
                }),
        );
        let context = EvaluationContext::default().with_custom_field(
            "invalid",
            EvaluationContextFieldValue::new_struct(Unsupported),
        );

        let error = client
            .evaluate("flag", &context)
            .await
            .expect_err("unsupported context should fail");

        assert_eq!(error.code(), ErrorCode::InvalidContext);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn header_precedence_multivalue_content_type_and_sensitivity() {
        let mut static_headers = HeaderMap::new();
        static_headers.insert(
            AUTHORIZATION,
            HeaderValue::from_static("Static lower-secret"),
        );
        static_headers.append("x-values", HeaderValue::from_static("static-one"));
        static_headers.append("x-values", HeaderValue::from_static("static-two"));
        static_headers.insert("x-static-only", HeaderValue::from_static("static-kept"));
        let client = build_client(
            FlagshipClientOptions::builder()
                .endpoint("http://127.0.0.1:1/evaluate")
                .auth_token("bearer-lower-secret")
                .static_headers(static_headers)
                .disable_timeout()
                .header_factory(|| async {
                    let mut headers = HeaderMap::new();
                    headers.insert(AUTHORIZATION, HeaderValue::from_static("Dynamic winner"));
                    headers.append("x-values", HeaderValue::from_static("dynamic-one"));
                    headers.append("x-values", HeaderValue::from_static("dynamic-two"));
                    headers.insert("x-dynamic-only", HeaderValue::from_static("dynamic-kept"));
                    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/custom"));

                    Ok(headers)
                }),
        );
        let body_request = RawRequest::new(
            Method::POST,
            Url::parse("http://127.0.0.1:1/evaluate").expect("test URL"),
            16,
            HeaderMap::new(),
        )
        .with_body(Vec::new());

        let headers = client
            .request_headers(&body_request)
            .await
            .expect("dynamic headers");
        let values = headers
            .get_all("x-values")
            .iter()
            .map(|value| value.to_str().expect("ASCII header"))
            .collect::<Vec<_>>();

        assert_eq!(headers[AUTHORIZATION], "Dynamic winner");
        assert_eq!(values, ["dynamic-one", "dynamic-two"]);
        assert_eq!(headers["x-static-only"], "static-kept");
        assert_eq!(headers["x-dynamic-only"], "dynamic-kept");
        assert_eq!(headers[CONTENT_TYPE], "application/custom");
        assert!(headers.values().all(HeaderValue::is_sensitive));
        let debug = format!("{headers:?}");
        assert!(!debug.contains("lower-secret"));
        assert!(!debug.contains("Dynamic winner"));

        let mut extra = HeaderMap::new();
        extra.insert(AUTHORIZATION, HeaderValue::from_static("Extra final"));
        extra.insert(CONTENT_TYPE, HeaderValue::from_static("application/final"));
        let request = RawRequest::new(
            Method::POST,
            Url::parse("http://127.0.0.1:1/evaluate").expect("test URL"),
            16,
            extra,
        )
        .with_body(Vec::new());
        let headers = client
            .request_headers(&request)
            .await
            .expect("extra headers");
        assert_eq!(headers[AUTHORIZATION], "Extra final");
        assert_eq!(headers[CONTENT_TYPE], "application/final");
        assert!(headers.values().all(HeaderValue::is_sensitive));

        let bearer_client = build_client(
            FlagshipClientOptions::builder()
                .endpoint("http://127.0.0.1:1/evaluate")
                .auth_token("bearer-alone")
                .disable_timeout(),
        );
        let bearer_headers = bearer_client
            .request_headers(&RawRequest::new(
                Method::GET,
                Url::parse("http://127.0.0.1:1/evaluate").expect("test URL"),
                16,
                HeaderMap::new(),
            ))
            .await
            .expect("bearer headers");
        assert_eq!(bearer_headers[AUTHORIZATION], "Bearer bearer-alone");
        assert!(bearer_headers[AUTHORIZATION].is_sensitive());
    }

    #[tokio::test]
    async fn oversized_content_length_success_is_terminal_but_error_keeps_status() {
        let (endpoint, _requests, server) = local_server(vec![(200, vec![b'x'; 9])]);
        let client = build_client(client_builder(&endpoint));
        let request = RawRequest::new(
            Method::GET,
            Url::parse(&endpoint).expect("test URL"),
            8,
            HeaderMap::new(),
        );

        let error = client
            .send_raw(&request)
            .await
            .expect_err("successful body exceeds limit");
        server.join().expect("test server did not panic");
        assert_eq!(error.code(), ErrorCode::ParseError);
        assert_eq!(error.status(), Some(200));
        assert!(!error.is_retryable());
        assert!(error.message().contains("8-byte"));

        let (endpoint, _requests, server) =
            local_server(vec![(400, vec![b'e'; ERROR_BODY_LIMIT + 1024])]);
        let client = build_client(client_builder(&endpoint));
        let error = client
            .evaluate("flag", &EvaluationContext::default())
            .await
            .expect_err("large error response should remain a status error");
        server.join().expect("test server did not panic");
        assert_eq!(error.code(), ErrorCode::BadRequest);
        assert_eq!(error.status(), Some(400));
        assert!(error.message().len() <= ERROR_MESSAGE_LIMIT);
    }

    #[tokio::test]
    async fn oversized_chunked_success_is_terminal() {
        let (endpoint, server) = chunked_server(200, vec![b"1234".to_vec(), b"56789".to_vec()]);
        let client = build_client(client_builder(&endpoint));
        let request = RawRequest::new(
            Method::GET,
            Url::parse(&endpoint).expect("test URL"),
            8,
            HeaderMap::new(),
        );

        let error = client
            .send_raw(&request)
            .await
            .expect_err("chunked response exceeds limit");
        server.join().expect("test server did not panic");

        assert_eq!(error.code(), ErrorCode::ParseError);
        assert_eq!(error.status(), Some(200));
        assert!(error.message().contains("8-byte"));
    }

    #[tokio::test]
    async fn dropping_evaluation_cancels_mid_request() {
        let (endpoint, accepted, release, server) = stalled_server();
        let client = build_client(client_builder(&endpoint));
        let task =
            tokio::spawn(
                async move { client.evaluate("flag", &EvaluationContext::default()).await },
            );

        tokio::task::spawn_blocking(move || accepted.recv())
            .await
            .expect("accept waiter")
            .expect("server accepted request");
        task.abort();
        assert!(
            task.await
                .expect_err("evaluation should be cancelled")
                .is_cancelled()
        );
        release.send(()).expect("release server");
        server.join().expect("test server did not panic");
    }

    #[test]
    fn response_errors_include_status_details_and_server_code() {
        let not_found = http_error(
            StatusCode::NOT_FOUND,
            br#"{"errorDetails":"missing","errorCode":"FLAG_UNKNOWN"}"#,
        );
        assert_eq!(not_found.code(), ErrorCode::FlagNotFound);
        assert_eq!(not_found.status(), Some(404));
        assert_eq!(not_found.message(), "missing");
        assert_eq!(not_found.server_code(), Some("FLAG_UNKNOWN"));

        let bad_request = http_error(StatusCode::BAD_REQUEST, b" invalid request ");
        assert_eq!(bad_request.code(), ErrorCode::BadRequest);
        assert_eq!(bad_request.message(), "invalid request");

        let general = http_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            br#"{"errorCode":"BUSY"}"#,
        );
        assert_eq!(general.code(), ErrorCode::General);
        assert_eq!(general.server_code(), Some("BUSY"));
        assert!(general.is_retryable());

        let parse = http_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            br#"{"success":false,"error":"Flag evaluation failed","errorCode":"PARSE_ERROR"}"#,
        );
        assert_eq!(parse.code(), ErrorCode::ParseError);
        assert_eq!(parse.status(), Some(500));
        assert!(!parse.is_retryable());

        let unsafe_detail = format!("line\n\u{202e}{}", "é".repeat(600));
        let body = serde_json::to_vec(&json!({
            "errorDetails": unsafe_detail,
            "errorCode": "BAD CODE",
            "errors": [{"code": "GENERIC_MUST_BE_IGNORED"}]
        }))
        .expect("error JSON");
        let sanitized = http_error(StatusCode::BAD_REQUEST, &body);
        assert!(sanitized.message().len() <= ERROR_MESSAGE_LIMIT);
        assert!(sanitized.message().contains("\\u{a}"));
        assert!(sanitized.message().contains("\\u{202e}"));
        assert!(sanitized.message().ends_with('…'));
        assert!(sanitized.server_code().is_none());
    }

    #[test]
    fn message_sanitization_escapes_invisible_characters_but_preserves_visible_text() {
        let message = concat!(
            "letters \"quotes\" emoji 😀 combining e\u{301} backslash\\ ",
            "\u{0}\n\u{ad}\u{2028}\u{2029}\u{200b}\u{200c}\u{200d}",
            "\u{2060}\u{2062}\u{feff}\u{202e}\u{e0061}"
        );
        let sanitized = sanitize_message(message);

        assert!(sanitized.starts_with("letters \"quotes\" emoji 😀 combining e\u{301} backslash"));
        for escaped in [
            "\\u{5c}",
            "\\u{0}",
            "\\u{a}",
            "\\u{ad}",
            "\\u{2028}",
            "\\u{2029}",
            "\\u{200b}",
            "\\u{200c}",
            "\\u{200d}",
            "\\u{2060}",
            "\\u{2062}",
            "\\u{feff}",
            "\\u{202e}",
            "\\u{e0061}",
        ] {
            assert!(sanitized.contains(escaped), "missing {escaped}");
        }
        for unsafe_character in [
            '\0',
            '\n',
            '\u{ad}',
            '\u{2028}',
            '\u{2029}',
            '\u{200b}',
            '\u{200c}',
            '\u{200d}',
            '\u{2060}',
            '\u{2062}',
            '\u{feff}',
            '\u{202e}',
            '\u{e0061}',
        ] {
            assert!(!sanitized.contains(unsafe_character));
        }

        for visible in [
            "e\u{301}",
            "\u{20dd}",
            "\u{fe0f}",
            "\u{1f3fb}",
            "\u{ff9e}",
            "\u{e01ef}",
        ] {
            assert_eq!(sanitize_message(visible), visible);
        }
        for (character, escaped) in [
            ('\u{a0}', "\\u{a0}"),
            ('\u{3000}', "\\u{3000}"),
            ('\u{600}', "\\u{600}"),
            ('\u{2065}', "\\u{2065}"),
            ('\u{e000}', "\\u{e000}"),
            ('\u{10fffd}', "\\u{10fffd}"),
            ('\u{fdd0}', "\\u{fdd0}"),
            ('\u{fffe}', "\\u{fffe}"),
            ('\u{10ffff}', "\\u{10ffff}"),
        ] {
            assert_eq!(sanitize_message(&character.to_string()), escaped);
        }

        let truncated = sanitize_message(&"é".repeat(ERROR_MESSAGE_LIMIT));
        assert!(truncated.len() <= ERROR_MESSAGE_LIMIT);
        assert!(truncated.ends_with('…'));
        assert!(truncated.is_char_boundary(truncated.len()));
    }

    #[test]
    fn malformed_trailing_and_oversized_responses_are_rejected_and_debug_is_redacted() {
        for body in [
            b"not JSON".as_slice(),
            br#"{"flagKey":"flag","value":true} trailing"#.as_slice(),
            br#"{"flagKey":"flag"}"#.as_slice(),
        ] {
            let error =
                parse_evaluation_response(StatusCode::OK, body).expect_err("invalid response");
            assert_eq!(error.code(), ErrorCode::ParseError);
            assert_eq!(error.status(), Some(200));
        }

        let oversized = body_too_large(StatusCode::OK, 1234);
        assert_eq!(oversized.code(), ErrorCode::ParseError);
        assert!(!oversized.is_retryable());
        assert!(oversized.message().contains("1234-byte"));

        let request = RawRequest::new(
            Method::POST,
            Url::parse("https://secret.example/evaluate?token=secret").expect("test URL"),
            EVALUATION_BODY_LIMIT,
            HeaderMap::new(),
        )
        .with_body(b"private context".to_vec());
        let debug = format!("{request:?}");
        assert!(!debug.contains("secret"));
        assert!(!debug.contains("private context"));
    }

    #[test]
    fn client_and_evaluation_future_are_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        fn assert_send<T: Send>(_: T) {}

        assert_send_sync::<FlagshipClient>();

        let options = FlagshipClientOptions::builder()
            .endpoint("http://127.0.0.1:1/evaluate")
            .http_client(reqwest::Client::new())
            .build()
            .expect("test options");
        let client = FlagshipClient::new(options);
        let cloned = client.clone();
        assert!(Arc::ptr_eq(&client.inner, &cloned.inner));
        let context = EvaluationContext::default();
        assert_send(client.evaluate("flag", &context));
    }

    #[test]
    fn client_debug_redacts_endpoint_and_token_but_reports_timeout() {
        let options = FlagshipClientOptions::builder()
            .endpoint("https://private-host.example/secret/evaluate")
            .auth_token("private-token")
            .timeout(Duration::from_secs(17))
            .http_client(reqwest::Client::new())
            .build()
            .expect("test options");
        let client = FlagshipClient::new(options);
        let debug = format!("{client:?}");

        assert!(debug.contains("17s"));
        assert!(!debug.contains("private-host"));
        assert!(!debug.contains("secret/evaluate"));
        assert!(!debug.contains("private-token"));
    }
}
