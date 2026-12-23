use super::super::error::{DecodeError, FeatureKind, UnsupportedFeatures};
use super::super::messages;
use super::super::ports::StreamDecoder;
use super::super::report::{ConversionContext, Usage};
use super::super::sse;
use super::state::{responses_response_id, ResponsesChatState};
use serde_json::Value;

pub struct ResponsesStreamDecoder {
    pub(super) state: ResponsesChatState,
}
impl ResponsesStreamDecoder {
    pub fn boxed(context: &ConversionContext) -> Box<dyn StreamDecoder + Send + Sync> {
        Box::new(Self {
            state: ResponsesChatState::new(context),
        })
    }
}
impl StreamDecoder for ResponsesStreamDecoder {
    fn feed(&mut self, bytes: &[u8]) -> Result<Vec<String>, DecodeError> {
        self.state.feed(bytes).map_err(DecodeError::from)
    }
    fn finish(&mut self) -> Result<Vec<String>, DecodeError> {
        self.state.finish().map_err(DecodeError::from)
    }
    fn usage(&self) -> Option<Usage> {
        Some(self.state.usage)
    }
    fn saw_terminal(&self) -> bool {
        self.state.terminal
    }
}

/// Composition-only streaming decoder: Responses → Chat SSE then the existing
/// Chat → Messages state machine.  There is intentionally no second direct
/// Responses → Messages protocol machine.
///
/// Exercised only by the unit tests below; direction strategies wire the direct
/// decoders, so non-test builds flag it as dead.
#[cfg_attr(not(test), allow(dead_code))]
pub struct ResponsesMessagesStreamDecoder {
    pub(super) chat: ResponsesStreamDecoder,
    pub(super) messages: Box<dyn StreamDecoder + Send + Sync>,
}
impl StreamDecoder for ResponsesMessagesStreamDecoder {
    fn feed(&mut self, bytes: &[u8]) -> Result<Vec<String>, DecodeError> {
        let events = self.chat.feed(bytes)?;
        let mut output = Vec::new();
        for event in events {
            if event.contains("codex.rate_limits") {
                output.push(event);
            } else {
                output.extend(self.messages.feed(event.as_bytes())?);
            }
        }
        Ok(output)
    }
    fn finish(&mut self) -> Result<Vec<String>, DecodeError> {
        let events = self.chat.finish()?;
        let mut output = Vec::new();
        for event in events {
            if event.contains("codex.rate_limits") {
                output.push(event);
            } else {
                output.extend(self.messages.feed(event.as_bytes())?);
            }
        }
        output.extend(self.messages.finish()?);
        Ok(output)
    }
    fn usage(&self) -> Option<Usage> {
        self.chat.usage()
    }
}

// ===========================================================================
// 路径① response direction: Messages → Responses.
// ===========================================================================

/// Chat SSE → Responses SSE streaming decoder.
///
/// Wraps `responses::convert_openai_sse_to_responses` (which owns the
/// per-stream item state) plus the byte-framed record buffer needed to survive
/// TCP splits, mirroring `encode_responses_buffered` in the legacy
/// ResponsesViaChat pump.  Emits `response.created`/`response.in_progress`
/// once before the first converted record; forwards `codex.rate_limits`
/// records verbatim; and at `finish()` synthesizes `response.completed` +
/// `[DONE]` via `create_synthetic_completed_events`.  A truncated mid-record
/// EOF (invalid JSON in the buffer) or a stream without a terminal
/// `finish_reason` still fails closed so the gateway can fail over before
/// committing the downstream response; a complete final record that merely
/// omits the blank-line terminator (e.g. `data: [DONE]` then EOF) is flushed
/// leniently instead of failing.
pub struct ChatToResponsesStreamDecoder {
    pending: Vec<u8>,
    state: crate::protocol::responses::StreamState,
    model: String,
    response_id: String,
    accumulated_content: String,
    usage: Usage,
    started: bool,
    terminal_seen: bool,
    /// 上游 [DONE] 已消费（#57 终止早退；finish_reason 不算——其后可能还有 usage 帧）。
    saw_done: bool,
    done: bool,
}

impl ChatToResponsesStreamDecoder {
    pub fn new(context: &ConversionContext) -> Self {
        Self {
            pending: Vec::new(),
            state: crate::protocol::responses::StreamState::with_custom_tool_names(
                &context.custom_tool_names,
            ),
            model: context.upstream_model.clone(),
            response_id: responses_response_id(&context.request_id),
            accumulated_content: String::new(),
            usage: Usage {
                usage_unknown: true,
                ..Usage::default()
            },
            started: false,
            terminal_seen: false,
            saw_done: false,
            done: false,
        }
    }
    pub fn boxed(context: &ConversionContext) -> Box<dyn StreamDecoder + Send + Sync> {
        Box::new(Self::new(context))
    }
    /// Emit the Responses preamble exactly once, before the first record.
    fn ensure_created(&mut self, output: &mut Vec<String>) {
        if !self.started {
            self.started = true;
            output.push(crate::protocol::responses::create_response_created_event(
                &self.model,
                &self.response_id,
            ));
        }
    }
    /// Convert one complete Chat SSE record into Responses SSE events.
    fn record(&mut self, record: &[u8]) -> Result<Vec<String>, UnsupportedFeatures> {
        let payload = sse::parse_data_payload(record)?;
        if payload.is_empty() {
            return Ok(Vec::new());
        }
        if payload == "[DONE]" {
            self.saw_done = true;
            return Ok(Vec::new());
        }
        let json: Value = serde_json::from_str(&payload).map_err(|_| {
            UnsupportedFeatures::single(FeatureKind::UnknownEvent, "/", "Chat SSE data is not JSON")
        })?;
        // `codex.rate_limits` has no Chat/Responses representation — forward the
        // raw record so the downstream client still observes the quota signal.
        // Forward-compatible defensive code: a standard Anthropic upstream never
        // emits this OpenAI-specific event, and in the real Messages→Responses
        // composition `MessagesSseState` rejects it before this branch could fire
        // (only the direct unit tests below exercise it).
        if json.get("type").and_then(Value::as_str) == Some("codex.rate_limits") {
            return Ok(vec![String::from_utf8_lossy(record).into_owned()]);
        }
        self.accumulate(&json);
        let text = String::from_utf8_lossy(record);
        Ok(crate::protocol::responses::convert_openai_sse_to_responses(
            &text,
            &self.model,
            &self.response_id,
            &self.accumulated_content,
            &mut self.state,
        ))
    }
    /// Accumulate text / usage / finish-reason observables from a Chat SSE
    /// record (mirrors `encode_responses_chunk`'s accumulation).
    fn accumulate(&mut self, json: &Value) {
        if let Some(content) = json
            .pointer("/choices/0/delta/content")
            .and_then(Value::as_str)
        {
            self.accumulated_content.push_str(content);
        }
        if let Some(usage) = json.get("usage") {
            if let Some(prompt) = usage.get("prompt_tokens").and_then(Value::as_u64) {
                self.usage.input_tokens = prompt;
            }
            if let Some(completion) = usage.get("completion_tokens").and_then(Value::as_u64) {
                self.usage.output_tokens = completion;
            }
            self.usage.usage_unknown = false;
        }
        if json
            .pointer("/choices/0/finish_reason")
            .and_then(Value::as_str)
            .is_some_and(|finish| !finish.is_empty())
        {
            self.terminal_seen = true;
        }
    }
}

impl StreamDecoder for ChatToResponsesStreamDecoder {
    fn feed(&mut self, bytes: &[u8]) -> Result<Vec<String>, DecodeError> {
        self.pending.extend_from_slice(bytes);
        if sse::pending_exceeded(&self.pending) {
            return Err(DecodeError::from(UnsupportedFeatures::single(
                FeatureKind::UnknownEvent,
                "/",
                sse::pending_overflow_message(),
            )));
        }
        let mut output = Vec::new();
        while let Some(end) = sse::record_end(&self.pending) {
            self.ensure_created(&mut output);
            let record: Vec<u8> = self.pending.drain(..end).collect();
            output.extend(self.record(&record).map_err(DecodeError::from)?);
        }
        Ok(output)
    }
    fn saw_terminal(&self) -> bool {
        self.saw_done
    }
    fn finish(&mut self) -> Result<Vec<String>, DecodeError> {
        let mut output = Vec::new();
        self.ensure_created(&mut output);
        // 宽容收尾：部分上游在最后一条记录后省略结尾空行即关闭连接（例如
        // `data: [DONE]` 后直接 EOF）。此时 pending 里是语法完整的记录，
        // 只差分帧终止符。先尝试按完整记录处理；仅当解析失败（真正的
        // mid-record 截断）时才 fail closed，保持故障换渠道语义不变。
        if !self.pending.is_empty() {
            let pending = std::mem::take(&mut self.pending);
            match self.record(&pending) {
                Ok(events) => {
                    output.extend(events);
                }
                Err(err) => {
                    // 兜底：无终止符尾部含多条 `data:` 行时（OpenAI Chat SSE
                    // 每条记录恒为单 data 行），逐行按独立记录宽容处理。
                    let lines: Vec<&[u8]> = pending
                        .split(|b| *b == b'\n')
                        .filter(|l| l.starts_with(b"data:"))
                        .collect();
                    if lines.len() > 1 {
                        let mut flushed = Vec::new();
                        let mut ok = true;
                        for line in lines {
                            match self.record(line) {
                                Ok(events) => flushed.extend(events),
                                Err(_) => {
                                    ok = false;
                                    break;
                                }
                            }
                        }
                        if ok {
                            output.extend(flushed);
                        } else {
                            return Err(DecodeError::from(
                                UnsupportedFeatures::single(
                                    FeatureKind::UnknownEvent,
                                    "/",
                                    format!("Chat SSE ended mid-record: {}", err.message),
                                ),
                            ));
                        }
                    } else {
                        return Err(DecodeError::from(UnsupportedFeatures::single(
                            FeatureKind::UnknownEvent,
                            "/",
                            format!("Chat SSE ended mid-record: {}", err.message),
                        )));
                    }
                }
            }
        }
        if !self.terminal_seen {
            return Err(DecodeError::from(UnsupportedFeatures::single(
                FeatureKind::UnknownEvent,
                "/",
                "Chat SSE ended without a terminal finish_reason",
            )));
        }
        if self.done {
            return Ok(Vec::new());
        }
        self.done = true;
        output.extend(
            crate::protocol::responses::create_synthetic_completed_events(
                &self.model,
                &self.response_id,
                &self.accumulated_content,
                &self.state,
                self.usage.input_tokens as i64,
                self.usage.output_tokens as i64,
            ),
        );
        output.push("data: [DONE]\n\n".to_string());
        Ok(output)
    }
    fn usage(&self) -> Option<Usage> {
        Some(self.usage)
    }
}

/// Composition-only streaming decoder: Messages SSE → Chat SSE then the new
/// Chat SSE → Responses SSE machine (mirror of `ResponsesMessagesStreamDecoder`
/// in reverse).  There is intentionally no second direct Messages → Responses
/// protocol machine.
///
/// The `codex.rate_limits` passthroughs in `feed`/`finish` are forward-compatible
/// defensive code: a standard Anthropic upstream never emits this OpenAI-specific
/// event, and `MessagesSseState` rejects it before the Messages leg could forward
/// it here.
pub struct MessagesResponsesStreamDecoder {
    messages: Box<dyn StreamDecoder + Send + Sync>,
    chat: ChatToResponsesStreamDecoder,
}
impl MessagesResponsesStreamDecoder {
    pub fn boxed(context: &ConversionContext) -> Box<dyn StreamDecoder + Send + Sync> {
        Box::new(Self {
            messages: messages::MessagesStreamDecoder::boxed(context),
            chat: ChatToResponsesStreamDecoder::new(context),
        })
    }
}
impl StreamDecoder for MessagesResponsesStreamDecoder {
    fn feed(&mut self, bytes: &[u8]) -> Result<Vec<String>, DecodeError> {
        let events = self.messages.feed(bytes)?;
        let mut output = Vec::new();
        for event in events {
            if event.contains("codex.rate_limits") {
                output.push(event);
            } else {
                output.extend(self.chat.feed(event.as_bytes())?);
            }
        }
        Ok(output)
    }
    fn finish(&mut self) -> Result<Vec<String>, DecodeError> {
        let events = self.messages.finish()?;
        let mut output = Vec::new();
        for event in events {
            if event.contains("codex.rate_limits") {
                output.push(event);
            } else {
                output.extend(self.chat.feed(event.as_bytes())?);
            }
        }
        output.extend(self.chat.finish()?);
        Ok(output)
    }
    fn usage(&self) -> Option<Usage> {
        self.messages.usage()
    }
}
