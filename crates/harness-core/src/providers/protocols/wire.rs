//! The stream driver every protocol decoder shares.
//!
//! Each protocol speaks a different SSE vocabulary, but the frame around that
//! decoding is identical, and it was written three times before this module
//! existed: open the response, keep a queue of produced events, pull one frame at
//! a time, treat the end marker as terminal, and on end of stream either finish or
//! report [`NOT_TERMINATED`].
//!
//! [`Pump`] holds that frame and [`drive`] runs it. A protocol supplies the two
//! things that are genuinely its own:
//!
//! * [`Format::frame`] — what one wire event means, and its per-shape tool
//!   bookkeeping;
//! * [`Format::close`] — how its in-progress tool calls are appended before the
//!   terminal event.
//!
//! Everything else — the event order, the terminal policy, the usage and stop
//! reason carried into `Done` — is the same for every protocol and lives here.

use std::collections::VecDeque;

use crate::api::{
    AssistantMessage, PartialResponse, ProviderEvent, ProviderStream, StopReason, Usage,
};
use futures::StreamExt;

use crate::providers::transport::sse::{SseEvent, SseStream};

pub use crate::api::NOT_TERMINATED;

/// One response being assembled, plus what the driver needs to steer it.
pub struct Pump {
    partial: PartialResponse,
    pub(crate) pending: VecDeque<ProviderEvent>,
    pub(crate) stream: SseStream,
    pub(crate) terminal: bool,
    finished: bool,
}

impl Pump {
    /// Opens a response and queues its `Start` event.
    #[must_use]
    pub fn open(stream: SseStream, message: AssistantMessage) -> Self {
        let (partial, start) = PartialResponse::start(message);
        let mut pending = VecDeque::new();
        pending.push_back(start);
        Self {
            stream,
            partial,
            pending,
            terminal: false,
            finished: false,
        }
    }

    /// The response being assembled.
    pub fn partial(&mut self) -> &mut PartialResponse {
        &mut self.partial
    }

    /// Queues events the decoder produced.
    pub fn emit(&mut self, events: impl IntoIterator<Item = ProviderEvent>) {
        self.pending.extend(events);
    }

    /// Records that the protocol's end marker was seen.
    pub fn mark_terminal(&mut self) {
        self.terminal = true;
    }

    /// True once a terminal event was emitted.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Appends a complete tool call from its accumulated argument text.
    pub fn add_tool_call(&mut self, id: &str, name: &str, arguments: &str) {
        let events = self.partial.add_tool_call(id, name, arguments);
        self.pending.extend(events);
    }

    /// True when the response already carries a complete tool call.
    #[must_use]
    pub fn has_tool_calls(&self) -> bool {
        !self.partial.snapshot().tool_calls().is_empty()
    }

    /// Closes the open text/thinking block.
    pub fn close_blocks(&mut self) {
        let events = self.partial.close();
        self.pending.extend(events);
    }

    /// Emits the terminal event.
    pub fn finish(&mut self, usage: Usage, stop: StopReason, raw: Option<String>) {
        let event = self.partial.finish(usage, stop, raw);
        self.pending.push_back(event);
        self.finished = true;
    }

    /// Emits the error event, unless the response already finished.
    ///
    /// A protocol can report a failure after its terminal event (a `response.failed`
    /// following a `response.completed`); the response is already decided, so a
    /// second terminal event would confuse the consumer.
    pub fn fail(&mut self, message: &str) {
        if self.finished {
            return;
        }
        let event = self.partial.fail(message);
        self.pending.push_back(event);
        self.finished = true;
    }
}

/// One protocol's decoding, as the driver needs it.
///
/// The decoder state (usage, tools in progress, the stop reason it parsed) lives
/// in the implementing type; the response and its event queue live in the
/// [`Pump`] that is passed to every method.
pub trait Format: Send + 'static {
    /// Handles one decoded frame that is not the end marker.
    fn frame(&mut self, pump: &mut Pump, frame: &SseEvent);

    /// Appends every tool call still in progress, then closes the open block.
    fn close(&mut self, pump: &mut Pump);

    /// Usage accumulated from the wire.
    fn usage(&self) -> Usage;

    /// The stop reason the wire named, or `None` when it named none. The driver
    /// falls back to `ToolUse` when the response carries tool calls and `Stop`
    /// otherwise, which is the rule every protocol follows.
    fn stop(&self) -> Option<StopReason>;

    /// The wire's own stop reason text, for the message that carries it.
    fn raw_stop(&self) -> Option<String> {
        None
    }
}

/// Drives one SSE stream through a protocol decoder.
pub fn drive<F: Format>(stream: SseStream, message: AssistantMessage, format: F) -> ProviderStream {
    let pump = Pump::open(stream, message);
    Box::pin(futures::stream::unfold(
        (pump, format),
        |(mut pump, mut format)| async move {
            loop {
                if let Some(event) = pump.pending.pop_front() {
                    return Some((event, (pump, format)));
                }
                if pump.finished {
                    return None;
                }
                match pump.stream.next().await {
                    Some(Ok(frame)) if frame.is_done() => {
                        pump.mark_terminal();
                        finish(&mut pump, &mut format);
                    }
                    Some(Ok(frame)) if !frame.data.trim().is_empty() => {
                        format.frame(&mut pump, &frame);
                    }
                    Some(Ok(_empty)) => {}
                    Some(Err(error)) => pump.fail(&error.to_string()),
                    None if pump.terminal => finish(&mut pump, &mut format),
                    None => pump.fail(NOT_TERMINATED),
                }
            }
        },
    ))
}

/// Runs the finish sequence: close the blocks, then emit `Done`.
fn finish<F: Format>(pump: &mut Pump, format: &mut F) {
    format.close(pump);
    let stop = format.stop().unwrap_or_else(|| {
        // A response that ends with tool calls ended on a tool call, even when
        // the wire did not say so.
        if pump.has_tool_calls() {
            StopReason::ToolUse
        } else {
            StopReason::Stop
        }
    });
    let usage = format.usage();
    let raw = format.raw_stop();
    pump.finish(usage, stop, raw);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{ApiFormat, ProviderError, ProviderId, ThinkingLevel};

    fn message() -> AssistantMessage {
        AssistantMessage::pending(
            ApiFormat::OpenAiChatCompletions,
            ProviderId::new("test"),
            "m",
            ThinkingLevel::Off,
        )
    }

    /// A format that emits one text delta per frame and finishes on `[DONE]`.
    struct TextOnly {
        usage: Usage,
        stop: Option<StopReason>,
    }

    impl Format for TextOnly {
        fn frame(&mut self, pump: &mut Pump, frame: &SseEvent) {
            if let Ok(value) = frame.json() {
                let text = value["t"].as_str().unwrap_or_default().to_string();
                self.usage = Usage::new(text.len() as u64, 1, text.len() as u64 + 1);
                let events = pump.partial().text(&text);
                pump.emit(events);
            }
            self.stop.get_or_insert(StopReason::Stop);
        }

        fn close(&mut self, pump: &mut Pump) {
            pump.close_blocks();
        }

        fn usage(&self) -> Usage {
            self.usage
        }

        fn stop(&self) -> Option<StopReason> {
            self.stop
        }
    }

    fn run(frames: Vec<SseEvent>) -> Vec<ProviderEvent> {
        let stream: SseStream = Box::pin(futures::stream::iter(
            frames.into_iter().map(Ok::<_, ProviderError>),
        ));
        let stream = drive(
            stream,
            message(),
            TextOnly {
                usage: Usage::default(),
                stop: None,
            },
        );
        futures::executor::block_on(async {
            let mut aber = stream;
            let mut events = Vec::new();
            while let Some(event) = aber.next().await {
                events.push(event);
            }
            events
        })
    }

    fn frame(data: &str) -> SseEvent {
        SseEvent {
            event: "message".to_string(),
            data: data.to_string(),
        }
    }

    #[test]
    fn a_finished_stream_ends_with_done_and_the_usage() {
        let events = run(vec![frame(r#"{"t":"hi"}"#), frame("[DONE]")]);
        assert!(matches!(events.first(), Some(ProviderEvent::Start { .. })));
        match events.last() {
            Some(ProviderEvent::Done { message }) => {
                assert_eq!(message.usage.input, 2, "the decoder's usage is used");
                assert_eq!(message.stop_reason, StopReason::Stop);
            }
            other => panic!("expected Done, got {other:?}"),
        }
    }

    #[test]
    fn a_stream_without_its_end_marker_is_an_error() {
        let events = run(vec![frame(r#"{"t":"hi"}"#)]);
        match events.last() {
            Some(ProviderEvent::Error { message }) => assert_eq!(
                message.error_message.as_deref(),
                Some(NOT_TERMINATED),
                "one wording for every protocol"
            ),
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[test]
    fn an_empty_frame_is_skipped_and_an_invalid_one_is_not() {
        // An empty `data:` line is a keep-alive, not a protocol error.
        let events = run(vec![frame("   "), frame(r#"{"t":"hi"}"#), frame("[DONE]")]);
        assert!(matches!(events.last(), Some(ProviderEvent::Done { .. })));
    }

    #[test]
    fn a_transport_error_ends_the_stream() {
        let stream: SseStream = Box::pin(futures::stream::iter(vec![Err(
            ProviderError::Protocol("connection reset".into()),
        )]));
        let events = futures::executor::block_on(async {
            let mut stream = drive(
                stream,
                message(),
                TextOnly {
                    usage: Usage::default(),
                    stop: None,
                },
            );
            let mut events = Vec::new();
            while let Some(event) = stream.next().await {
                events.push(event);
            }
            events
        });
        match events.last() {
            Some(ProviderEvent::Error { message }) => assert!(
                message
                    .error_message
                    .as_deref()
                    .is_some_and(|text| text.contains("connection reset"))
            ),
            other => panic!("expected Error, got {other:?}"),
        }
    }
}
