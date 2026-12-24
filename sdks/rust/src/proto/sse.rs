//! Pure Sans-I/O incremental WHATWG Server-Sent Events (SSE) parser and
//! Flagship configuration event decoder.
//!
//! Strictly chunk-boundary invariant: feeding bytes in 1-byte chunks produces
//! identical [`SseFrame`], `retry_ms`, and `saw_activity` outputs to feeding
//! the entire stream at once.

use std::fmt;
use std::mem;

use super::sanitize::sanitize_text;
use super::types::{ConfigVersion, MAX_SSE_EVENT_BYTES, MAX_SSE_LINE_BYTES};

/// A single decoded WHATWG Server-Sent Event frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame {
    /// Optional event type from `event:`.
    pub event: Option<String>,
    /// Concatenated payload from one or more `data:` lines joined by `'\n'`.
    pub data: String,
    /// Current `last-event-id` active when this frame was dispatched.
    pub id: Option<String>,
    /// Optional reconnection delay in milliseconds from `retry:` within this block.
    pub retry: Option<u64>,
}

/// Output produced by [`SseParser::feed`] for a single byte chunk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SseFeedOutput {
    /// Complete [`SseFrame`]s terminated within this chunk.
    pub frames: Vec<SseFrame>,
    /// `true` if any complete line (including comment keepalives such as
    /// `: keepalive\n\n`, fields, or frame boundaries) was parsed in this chunk.
    ///
    /// I/O drivers should reset their SSE inactivity timeout whenever `saw_activity`
    /// is `true`.
    pub saw_activity: bool,
    /// Most recent valid `retry:` delay (in milliseconds) observed in this chunk,
    /// taking effect immediately even when the block carries no `data:` lines.
    pub retry_ms: Option<u64>,
}

/// Error returned by [`SseParser`] when an incoming byte stream violates limits
/// or UTF-8 validity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseParseError {
    /// A single line exceeded `limit` bytes before its line terminator.
    LineTooLong {
        /// Configured maximum line length in bytes.
        limit: usize,
    },
    /// Accumulated fields for a single event exceeded `limit` bytes.
    EventTooLarge {
        /// Configured maximum event payload size in bytes.
        limit: usize,
    },
    /// A line contained invalid UTF-8 bytes.
    InvalidUtf8,
}

impl fmt::Display for SseParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LineTooLong { limit } => {
                write!(f, "SSE line exceeded maximum length of {limit} bytes")
            }
            Self::EventTooLarge { limit } => {
                write!(f, "SSE event exceeded maximum size of {limit} bytes")
            }
            Self::InvalidUtf8 => f.write_str("SSE stream contained invalid UTF-8"),
        }
    }
}

impl std::error::Error for SseParseError {}

/// Error returned by [`SseParser::feed`] preserving any valid frames and
/// activity already parsed earlier in the same chunk before the error occurred.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFeedError {
    /// The underlying SSE parse violation.
    pub error: SseParseError,
    /// Valid frames, activity signal, and `retry:` updates parsed earlier in the
    /// chunk before `error` was encountered.
    pub partial: SseFeedOutput,
}

impl fmt::Display for SseFeedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.error, f)
    }
}

impl std::error::Error for SseFeedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// Decoded Flagship configuration-change event carried inside an [`SseFrame`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigStreamEvent {
    /// Flag configuration changed; `version` is `Some` when the frame carries an
    /// `etag`/`version` digest (hinted refetch with `?flagConfigEtag=`), or `None`
    /// for a versionless `refetchEvaluation` frame (unversioned refetch keeping
    /// SSE discovery enabled).
    Changed {
        /// Target configuration version hash advertised by the server, if present.
        version: Option<ConfigVersion>,
    },
    /// Explicit application deletion or revocation (`deleted` / `revoked` event).
    Deleted,
    /// Keepalive / heartbeat event with no configuration change.
    Heartbeat,
    /// Unknown forward-compatible event type that callers should safely ignore.
    Unknown {
        /// Sanitized event type name.
        event_type: String,
    },
}

/// Error returned when decoding a Flagship [`ConfigStreamEvent`] from an [`SseFrame`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigEventDecodeError {
    message: String,
}

impl ConfigEventDecodeError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// Returns the sanitized diagnostic message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ConfigEventDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ConfigEventDecodeError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BomState {
    Start,
    SeenEf,
    SeenEfBb,
    Done,
}

/// Incremental, chunk-boundary-invariant WHATWG SSE stream parser.
#[derive(Debug, Clone)]
pub struct SseParser {
    max_line_bytes: usize,
    max_event_bytes: usize,
    bom_state: BomState,
    pending_cr: bool,
    line_buf: Vec<u8>,
    event_type: Option<String>,
    data_buf: String,
    has_data: bool,
    pending_id: Option<String>,
    committed_last_event_id: Option<String>,
    last_retry_ms: Option<u64>,
    pending_retry: Option<u64>,
    event_bytes: usize,
}

impl Default for SseParser {
    fn default() -> Self {
        Self::new()
    }
}

impl SseParser {
    /// Creates an [`SseParser`] with Flagship's default line and event byte limits
    /// ([`MAX_SSE_LINE_BYTES`] and [`MAX_SSE_EVENT_BYTES`]).
    #[must_use]
    pub const fn new() -> Self {
        Self::with_limits(MAX_SSE_LINE_BYTES, MAX_SSE_EVENT_BYTES)
    }

    /// Creates an [`SseParser`] with explicit per-line and per-event byte limits.
    #[must_use]
    pub const fn with_limits(max_line_bytes: usize, max_event_bytes: usize) -> Self {
        Self {
            max_line_bytes,
            max_event_bytes,
            bom_state: BomState::Start,
            pending_cr: false,
            line_buf: Vec::new(),
            event_type: None,
            data_buf: String::new(),
            has_data: false,
            pending_id: None,
            committed_last_event_id: None,
            last_retry_ms: None,
            pending_retry: None,
            event_bytes: 0,
        }
    }

    /// Returns the most recent committed `id:` value observed on this stream.
    ///
    /// Per WHATWG HTML §9.2.6, `id:` fields are buffered per event block and
    /// only committed when the block terminates on a blank line (dispatch), so
    /// an incomplete trailing block discarded at EOF never alters `last_event_id`.
    #[must_use]
    pub fn last_event_id(&self) -> Option<&str> {
        self.committed_last_event_id.as_deref()
    }

    /// Returns the most recent valid `retry:` delay (in milliseconds) observed
    /// on this stream, including `retry:` fields received in blocks with no `data:`.
    #[must_use]
    pub const fn last_retry_ms(&self) -> Option<u64> {
        self.last_retry_ms
    }

    /// Feeds the next raw byte chunk into the parser and returns all complete
    /// [`SseFrame`]s, activity signals, and `retry:` updates observed in this chunk.
    ///
    /// # Errors
    ///
    /// Returns [`SseFeedError`] if a line exceeds `max_line_bytes`, an event
    /// exceeds `max_event_bytes`, or a completed line is not valid UTF-8. Any
    /// complete frames parsed earlier in `chunk` before the error are preserved
    /// in [`SseFeedError::partial`].
    pub fn feed(&mut self, chunk: &[u8]) -> Result<SseFeedOutput, SseFeedError> {
        let mut output = SseFeedOutput::default();
        for &byte in chunk {
            if let Err(error) = self.feed_byte(byte, &mut output) {
                return Err(SseFeedError {
                    error,
                    partial: output,
                });
            }
        }
        Ok(output)
    }

    /// Finalizes the stream at EOF per WHATWG HTML §9.2.6.
    ///
    /// Any incomplete trailing line or buffered event that did not receive a
    /// closing blank line is **discarded** and never dispatched. Preserves
    /// [`Self::last_event_id`] and [`Self::last_retry_ms`].
    pub fn finish(&mut self) {
        self.bom_state = BomState::Done;
        self.pending_cr = false;
        self.line_buf.clear();
        self.event_type = None;
        self.data_buf.clear();
        self.has_data = false;
        self.pending_id = None;
        self.pending_retry = None;
        self.event_bytes = 0;
    }

    fn feed_byte(&mut self, byte: u8, output: &mut SseFeedOutput) -> Result<(), SseParseError> {
        // Incrementally strip a single leading UTF-8 BOM (EF BB BF) at stream start.
        match self.bom_state {
            BomState::Start => {
                if byte == 0xef {
                    self.bom_state = BomState::SeenEf;
                    return Ok(());
                }
                self.bom_state = BomState::Done;
            }
            BomState::SeenEf => {
                if byte == 0xbb {
                    self.bom_state = BomState::SeenEfBb;
                    return Ok(());
                }
                self.bom_state = BomState::Done;
                self.process_stream_byte(0xef, output)?;
            }
            BomState::SeenEfBb => {
                self.bom_state = BomState::Done;
                if byte == 0xbf {
                    return Ok(());
                }
                self.process_stream_byte(0xef, output)?;
                self.process_stream_byte(0xbb, output)?;
            }
            BomState::Done => {}
        }

        self.process_stream_byte(byte, output)
    }

    fn process_stream_byte(
        &mut self,
        byte: u8,
        output: &mut SseFeedOutput,
    ) -> Result<(), SseParseError> {
        if self.pending_cr {
            self.pending_cr = false;
            if byte == b'\n' {
                return Ok(());
            }
        }

        match byte {
            b'\r' => {
                self.pending_cr = true;
                self.process_completed_line(output)
            }
            b'\n' => self.process_completed_line(output),
            other => self.push_line_byte(other),
        }
    }

    fn push_line_byte(&mut self, byte: u8) -> Result<(), SseParseError> {
        if self.line_buf.len() >= self.max_line_bytes {
            return Err(SseParseError::LineTooLong {
                limit: self.max_line_bytes,
            });
        }
        self.line_buf.push(byte);
        Ok(())
    }

    fn process_completed_line(&mut self, output: &mut SseFeedOutput) -> Result<(), SseParseError> {
        let raw_line = mem::take(&mut self.line_buf);
        let line = std::str::from_utf8(&raw_line).map_err(|_| SseParseError::InvalidUtf8)?;

        if line.is_empty() {
            if let Some(frame) = self.dispatch_pending_frame() {
                output.saw_activity = true;
                output.frames.push(frame);
            }
            return Ok(());
        }

        // Comment line (e.g. Flagship `: keepalive\n\n` or `: connected\n\n`):
        // ignore payload, but record stream liveness so inactivity timers reset.
        if line.starts_with(':') {
            output.saw_activity = true;
            return Ok(());
        }

        output.saw_activity = true;

        let (field, value) = match line.split_once(':') {
            Some((name, rest)) => (name, rest.strip_prefix(' ').unwrap_or(rest)),
            None => (line, ""),
        };

        match field {
            "event" => {
                self.account_event_bytes(value.len())?;
                self.event_type = Some(value.to_owned());
            }
            "data" => {
                let extra = value.len() + usize::from(self.has_data);
                self.account_event_bytes(extra)?;
                if self.has_data {
                    self.data_buf.push('\n');
                }
                self.data_buf.push_str(value);
                self.has_data = true;
            }
            "id" => {
                // WHATWG §9.2.6: ignore id fields containing U+0000 NULL; buffer
                // until dispatch on a blank line so EOF discards uncommitted IDs.
                if !value.contains('\0') {
                    self.account_event_bytes(value.len())?;
                    self.pending_id = Some(value.to_owned());
                }
            }
            "retry" => {
                // WHATWG §9.2.6: reconnection time takes effect immediately even
                // if this block never dispatches a data event.
                if !value.is_empty()
                    && value.bytes().all(|b| b.is_ascii_digit())
                    && let Ok(ms) = value.parse::<u64>()
                {
                    self.last_retry_ms = Some(ms);
                    self.pending_retry = Some(ms);
                    output.retry_ms = Some(ms);
                }
            }
            _ => {
                // Unknown field names are ignored per WHATWG SSE specification.
            }
        }

        Ok(())
    }

    fn account_event_bytes(&mut self, added: usize) -> Result<(), SseParseError> {
        let next = self.event_bytes.saturating_add(added);
        if next > self.max_event_bytes {
            return Err(SseParseError::EventTooLarge {
                limit: self.max_event_bytes,
            });
        }
        self.event_bytes = next;
        Ok(())
    }

    fn dispatch_pending_frame(&mut self) -> Option<SseFrame> {
        let event = self.event_type.take();
        let retry = self.pending_retry.take();
        self.event_bytes = 0;

        // WHATWG HTML §9.2.6 "Dispatch the event" Step 1: commit the buffered
        // last-event-id when the event block terminates on a blank line.
        if let Some(id) = self.pending_id.take() {
            self.committed_last_event_id = Some(id);
        }

        if !self.has_data {
            return None;
        }

        self.has_data = false;
        let data = mem::take(&mut self.data_buf);

        Some(SseFrame {
            event,
            data,
            id: self.committed_last_event_id.clone(),
            retry,
        })
    }
}

/// Decodes a Flagship configuration stream event from a parsed [`SseFrame`].
///
/// Supports Flagship's wire schema:
/// - `data: {"type":"refetchEvaluation","etag":"<version>"}` -> [`ConfigStreamEvent::Changed`] with `version: Some(...)`
/// - `data: {"type":"refetchEvaluation"}` (no `etag` or `etag: null`) -> [`ConfigStreamEvent::Changed`] with `version: None`
/// - `refetchEvaluation` or `changed` events carrying an invalid or non-string `etag`/`version`
///   emit a warning and degrade to [`ConfigStreamEvent::Changed`] with `version: None` so the
///   SSE stream stays alive and triggers an unhinted refetch.
/// - Explicit `deleted` / `revoked` events -> [`ConfigStreamEvent::Deleted`]
/// - Explicit `heartbeat` / `keepalive` / `ping` events -> [`ConfigStreamEvent::Heartbeat`]
/// - Unknown future event types -> [`ConfigStreamEvent::Unknown`] (safely ignored)
///
/// # Errors
///
/// Returns [`ConfigEventDecodeError`] if the frame payload is malformed JSON,
/// is not a JSON object, or is missing a string `type` field.
pub fn parse_configuration_event(
    frame: &SseFrame,
) -> Result<ConfigStreamEvent, ConfigEventDecodeError> {
    if matches!(
        frame.event.as_deref(),
        Some("heartbeat" | "keepalive" | "ping")
    ) {
        return Ok(ConfigStreamEvent::Heartbeat);
    }

    let trimmed = frame.data.trim();
    if trimmed.is_empty() {
        return Ok(ConfigStreamEvent::Heartbeat);
    }

    let value: serde_json::Value = serde_json::from_str(trimmed)
        .map_err(|_| ConfigEventDecodeError::new("SSE configuration event is not valid JSON"))?;
    let Some(obj) = value.as_object() else {
        return Err(ConfigEventDecodeError::new(
            "SSE configuration event payload must be a JSON object",
        ));
    };

    let event_type = obj
        .get("type")
        .and_then(serde_json::Value::as_str)
        .or(frame.event.as_deref())
        .ok_or_else(|| {
            ConfigEventDecodeError::new("SSE configuration event is missing a string 'type' field")
        })?;

    match event_type {
        "refetchEvaluation" => {
            let field = obj
                .get("etag")
                .filter(|v| !v.is_null())
                .or_else(|| obj.get("version").filter(|v| !v.is_null()));
            let version = parse_event_version("refetchEvaluation", field, false);
            Ok(ConfigStreamEvent::Changed { version })
        }
        "changed" => {
            let field = obj
                .get("version")
                .filter(|v| !v.is_null())
                .or_else(|| obj.get("etag").filter(|v| !v.is_null()));
            let version = parse_event_version("changed", field, true);
            Ok(ConfigStreamEvent::Changed { version })
        }
        "deleted" | "revoked" => Ok(ConfigStreamEvent::Deleted),
        "heartbeat" | "keepalive" => Ok(ConfigStreamEvent::Heartbeat),
        other => Ok(ConfigStreamEvent::Unknown {
            event_type: sanitize_text(other, 64),
        }),
    }
}

fn parse_event_version(
    event_type: &'static str,
    field: Option<&serde_json::Value>,
    warn_if_missing: bool,
) -> Option<ConfigVersion> {
    match field {
        Some(serde_json::Value::String(raw)) => match ConfigVersion::new(raw) {
            Ok(version) => Some(version),
            Err(err) => {
                tracing::warn!(
                    event_type,
                    reason = %err,
                    "SSE configuration event carried an invalid version; falling back to unhinted refetch"
                );
                None
            }
        },
        Some(_) => {
            tracing::warn!(
                event_type,
                reason = "non_string_version",
                "SSE configuration event version field was not a string; falling back to unhinted refetch"
            );
            None
        }
        None => {
            if warn_if_missing {
                tracing::warn!(
                    event_type,
                    reason = "missing_version",
                    "SSE configuration event is missing a version field; falling back to unhinted refetch"
                );
            }
            None
        }
    }
}
