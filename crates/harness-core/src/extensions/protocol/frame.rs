//! What crosses the pipe: one JSON object per line, in both directions.

use crate::api::{
    AccountCredits, AuthMethodKind, CapabilityKind, CompletionRequest, Credential,
    CreditsCapability, InteractionOutcome, InteractionRequest, ModelId, ModelInfo, ProviderError,
    ProviderEvent, ProviderMetadata,
};
use serde::{Deserialize, Serialize};

/// Largest single frame the host accepts.
///
/// A provider streams text deltas, and a tool result can hold a file; both are
/// far below this. The cap exists so a broken or hostile extension cannot make
/// the host allocate without bound.
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// What an extension says it is, before it registers anything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionIdentity {
    /// Package id, equal to the directory it was discovered in.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Package version.
    pub version: String,
    /// One-line description.
    #[serde(default)]
    pub description: String,
}

/// A capability the extension is about to register.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityDescriptor {
    /// What kind it is.
    pub kind: CapabilityKind,
    /// Its id inside its kind (`provider` id, tool name, frontend id).
    pub id: String,
    /// The name an interface shows.
    pub name: String,
    /// Provider metadata, when the capability is a provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderMetadata>,
}

impl CapabilityDescriptor {
    /// A provider capability.
    #[must_use]
    pub fn provider(metadata: ProviderMetadata) -> Self {
        Self {
            kind: CapabilityKind::Provider,
            id: metadata.id.to_string(),
            name: metadata.display_name.clone(),
            provider: Some(metadata),
        }
    }
}

/// One way to sign in, as a descriptor the runtime turns into an
/// [`crate::api::AuthMethod`].
///
/// The flow itself cannot cross the pipe: the descriptor names a method, and
/// asking for it runs the flow on the extension's side.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthMethodDescriptor {
    /// Method id, unique within the provider.
    pub id: String,
    /// Label a picker shows.
    pub label: String,
    /// One-line explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Which dialog shape it needs.
    pub kind: AuthMethodKind,
}

/// The provider facts the runtime reads synchronously.
///
/// They arrive with the registration and again after anything that can change
/// them, so a `DefaultModel` or a `Readiness` question never needs the pipe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderState {
    /// Why the provider cannot serve, or `None` when it can.
    pub readiness: Option<String>,
    /// The provider's own default model.
    pub default_model: Option<ModelId>,
    /// How automatic model selection is restricted, when the provider sets a
    /// rule. It travels with the state so a packaged provider is selected with
    /// the same spending policy as a linked one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<crate::api::ModelSelection>,
    /// The ways a user can sign in.
    pub auth_methods: Vec<AuthMethodDescriptor>,
    /// Whether credits can ever be reported.
    pub credits_capability: CreditsCapability,
}

impl Default for ProviderState {
    fn default() -> Self {
        Self {
            readiness: None,
            default_model: None,
            selection: None,
            auth_methods: Vec::new(),
            credits_capability: CreditsCapability::Unavailable,
        }
    }
}

/// A call the host makes on a capability.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", content = "params", rename_all = "snake_case")]
pub enum Request {
    /// The provider's model catalog, as it is cached.
    Models,
    /// A fresh fetch, replacing the cached catalog.
    Refresh,
    /// The provider's own default model, if it chooses one.
    DefaultModel,
    /// One streaming completion.
    Stream(Box<CompletionRequest>),
    /// Adopt a credential.
    SetCredential(Credential),
    /// Why the provider cannot serve, or nothing when it can.
    Readiness,
    /// Everything the runtime caches, after something changed it.
    State,
    /// Check a credential before it is stored.
    Verify(Credential),
    /// The account's credit balance.
    Credits,
    /// Whether credits can ever be reported.
    CreditsCapability,
    /// The ways a user can sign in.
    AuthMethods,
    /// Run one sign-in flow.
    Login {
        /// Method id from [`Request::AuthMethods`].
        method: String,
    },
}

/// The answer to a [`Request`], for the calls that have one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reply", content = "value", rename_all = "snake_case")]
pub enum Reply {
    /// Done, with nothing to return.
    Unit,
    /// The catalog.
    Models(Vec<ModelInfo>),
    /// The provider's default model.
    DefaultModel(Option<ModelId>),
    /// A readiness note.
    Readiness(Option<String>),
    /// The credit balance.
    Credits(Option<AccountCredits>),
    /// Whether credits are available at all.
    CreditsCapability(CreditsCapability),
    /// The sign-in methods.
    AuthMethods(Vec<AuthMethodDescriptor>),
    /// A credential produced by a sign-in flow.
    Credential(Credential),
    /// The provider state after a change, for the runtime's cached getters.
    State(Box<ProviderState>),
    /// The user's answer to an interaction.
    Outcome(Box<InteractionOutcome>),
}

/// A call an extension makes back to the host while answering one of its own.
///
/// The auth flows need this: the extension runs the flow, but the questions are
/// asked in the interface, which only the host can reach.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "call", content = "params", rename_all = "snake_case")]
pub enum Call {
    /// Ask the user one question and wait for the answer.
    Ask(Box<InteractionRequest>),
    /// Report progress the user should see while the flow runs.
    Progress {
        /// What is happening, in one line.
        message: String,
    },
}

/// The host's answer to a [`Call`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reply", content = "value", rename_all = "snake_case")]
pub enum CallReply {
    /// The user answered, or the request was retired.
    Outcome(Box<InteractionOutcome>),
    /// Done, with nothing to return.
    Unit,
}

/// A failure, in the one shape both sides can carry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "error", rename_all = "snake_case")]
#[non_exhaustive]
pub enum WireError {
    /// A provider failure, reconstructed exactly on the other side.
    #[error("{0}")]
    Provider(ProviderError),
    /// Anything else: a protocol mistake, a missing capability, a runtime error.
    #[error("{message}")]
    Message {
        /// What went wrong.
        message: String,
    },
}

impl WireError {
    /// A plain message.
    #[must_use]
    pub fn message(message: impl Into<String>) -> Self {
        Self::Message {
            message: message.into(),
        }
    }
}

impl From<ProviderError> for WireError {
    fn from(error: ProviderError) -> Self {
        Self::Provider(error)
    }
}

/// Why the host refused an extension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reject {
    /// What is wrong, in one line the user can act on.
    pub reason: String,
}

/// One line of the conversation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Frame {
    /// Extension → host: what this program is.
    Hello {
        /// The contract version it was built against.
        api: String,
        /// Its identity.
        extension: ExtensionIdentity,
        /// Its process id, for diagnostics.
        pid: u32,
    },
    /// Host → extension: the handshake succeeded.
    Welcome {
        /// The contract version the host speaks.
        api: String,
        /// Where the package may read its own settings from, when the host has
        /// one: `<config dir>/extensions/<id>/config.toml`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        config_dir: Option<std::path::PathBuf>,
    },
    /// Host → extension: the handshake failed; exit.
    Reject(Reject),
    /// Extension → host: the capabilities it is registering.
    Register {
        /// One entry per capability.
        capabilities: Vec<CapabilityDescriptor>,
        /// The provider facts the runtime reads synchronously.
        ///
        /// `auth_methods`, `default_model`, `readiness` and `credits_capability`
        /// are not async, so they cannot round-trip; the extension reports them
        /// here, and again whenever they change.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_state: Option<Box<ProviderState>>,
    },
    /// Extension → host: initialization is complete.
    Ready,
    /// Host → extension: do something.
    Call {
        /// Correlation id, unique for the life of the process.
        id: u64,
        /// What to do.
        request: Request,
    },
    /// Extension → host: part of a streaming answer.
    Event {
        /// The call it belongs to.
        id: u64,
        /// One provider event.
        event: ProviderEvent,
    },
    /// Extension → host: the answer to a [`Frame::Call`].
    Reply {
        /// The call it answers.
        id: u64,
        /// What it produced.
        reply: Reply,
    },
    /// Extension → host: a streaming call produced everything it will.
    End {
        /// The call that finished.
        id: u64,
    },
    /// Either direction: a call failed.
    Error {
        /// The call that failed.
        id: u64,
        /// Why.
        error: WireError,
    },
    /// Host → extension: stop working on a call. Always allowed; a cancelled
    /// call is not an answered one.
    Cancel {
        /// The call to stop.
        id: u64,
    },
    /// Extension → host: a call *back*, for something only the host can do.
    CallBack {
        /// Correlation id in the extension's own space.
        id: u64,
        /// What it needs.
        call: Call,
    },
    /// Host → extension: the answer to a [`Frame::CallBack`].
    CallResult {
        /// The call back it answers.
        id: u64,
        /// What it produced.
        reply: CallReply,
    },
    /// Host → extension: release everything and exit.
    Shutdown,
}

impl Frame {
    /// The correlation id, when the frame carries one.
    #[must_use]
    pub fn id(&self) -> Option<u64> {
        match self {
            Self::Call { id, .. }
            | Self::Event { id, .. }
            | Self::Reply { id, .. }
            | Self::End { id }
            | Self::Error { id, .. }
            | Self::Cancel { id }
            | Self::CallBack { id, .. }
            | Self::CallResult { id, .. } => Some(*id),
            Self::Hello { .. }
            | Self::Welcome { .. }
            | Self::Reject(_)
            | Self::Register { .. }
            | Self::Ready
            | Self::Shutdown => None,
        }
    }
}

/// Reads one frame, refusing a line longer than [`MAX_FRAME_BYTES`].
///
/// The line is read incrementally and the cap is enforced while reading, so an
/// extension that sends a gigabyte without a newline cannot make the host
/// allocate it: the read stops at the limit and the caller stops the process.
///
/// # Errors
///
/// Fails on a read error, on a line that is not UTF-8 or not JSON, and on a frame
/// over the cap. A caller treats all of those as "this extension is broken".
pub async fn read_frame<R>(reader: &mut R) -> Result<Option<Frame>, FrameError>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    use tokio::io::AsyncBufReadExt as _;
    let mut bytes: Vec<u8> = Vec::new();
    let mut any = false;
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|error| FrameError::Io(error.to_string()))?;
        if available.is_empty() {
            if !any {
                return Ok(None);
            }
            break;
        }
        any = true;
        let found = available.iter().position(|byte| *byte == b'\n');
        let take = found.map_or(available.len(), |index| index + 1);
        bytes.extend_from_slice(&available[..take.min(MAX_FRAME_BYTES + 1)]);
        reader.consume(take);
        if bytes.len() > MAX_FRAME_BYTES {
            return Err(FrameError::TooLarge {
                bytes: bytes.len(),
                limit: MAX_FRAME_BYTES,
            });
        }
        if found.is_some() {
            break;
        }
    }
    let line = std::str::from_utf8(&bytes)
        .map_err(|error| FrameError::Malformed(format!("not UTF-8: {error}")))?;
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err(FrameError::Malformed("an empty line".to_string()));
    }
    serde_json::from_str(trimmed)
        .map(Some)
        .map_err(|error| FrameError::Malformed(format!("{error}: {}", excerpt(trimmed))))
}

/// Writes one frame and flushes it.
///
/// # Errors
///
/// Fails when the pipe is closed or the frame cannot be encoded.
pub async fn write_frame<W>(writer: &mut W, frame: &Frame) -> Result<(), FrameError>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncWriteExt as _;
    let mut line =
        serde_json::to_string(frame).map_err(|error| FrameError::Malformed(error.to_string()))?;
    if line.len() > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge {
            bytes: line.len(),
            limit: MAX_FRAME_BYTES,
        });
    }
    line.push('\n');
    writer
        .write_all(line.as_bytes())
        .await
        .map_err(|error| FrameError::Io(error.to_string()))?;
    writer
        .flush()
        .await
        .map_err(|error| FrameError::Io(error.to_string()))
}

/// Why a frame could not be read or written.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    /// The pipe failed.
    #[error("the extension pipe failed: {0}")]
    Io(String),
    /// The line was not a frame.
    #[error("the extension sent something that is not a frame ({0})")]
    Malformed(String),
    /// The line was too long.
    #[error("the extension sent {bytes} bytes in one frame, over the {limit}-byte limit")]
    TooLarge {
        /// What it sent.
        bytes: usize,
        /// What is allowed.
        limit: usize,
    },
}

fn excerpt(text: &str) -> String {
    let mut kept: String = text.chars().take(120).collect();
    if text.chars().count() > 120 {
        kept.push('…');
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(frame: &Frame) {
        let line = serde_json::to_string(&frame).unwrap();
        let back: Frame = serde_json::from_str(&line).unwrap();
        assert_eq!(
            serde_json::to_string(&back).unwrap(),
            line,
            "a frame survives the wire unchanged"
        );
    }

    #[test]
    fn every_frame_round_trips() {
        roundtrip(&Frame::Hello {
            api: "1".to_string(),
            extension: ExtensionIdentity {
                id: "demo".to_string(),
                name: "Demo".to_string(),
                version: "1.0.0".to_string(),
                description: String::new(),
            },
            pid: 42,
        });
        roundtrip(&Frame::Welcome {
            api: "1".to_string(),
            config_dir: None,
        });
        roundtrip(&Frame::Reject(Reject {
            reason: "nope".to_string(),
        }));
        roundtrip(&Frame::Register {
            capabilities: Vec::new(),
            provider_state: None,
        });
        roundtrip(&Frame::Ready);
        roundtrip(&Frame::Call {
            id: 7,
            request: Request::Models,
        });
        roundtrip(&Frame::Call {
            id: 8,
            request: Request::Login {
                method: "api-key".to_string(),
            },
        });
        roundtrip(&Frame::Reply {
            id: 7,
            reply: Reply::Unit,
        });
        roundtrip(&Frame::End { id: 7 });
        roundtrip(&Frame::Error {
            id: 7,
            error: WireError::message("boom"),
        });
        roundtrip(&Frame::Cancel { id: 7 });
        roundtrip(&Frame::Shutdown);
    }

    #[test]
    fn a_request_is_tagged_by_operation() {
        let json = serde_json::to_value(Request::Refresh).unwrap();
        assert_eq!(json["op"], "refresh");
        let json = serde_json::to_value(Request::DefaultModel).unwrap();
        assert_eq!(json["op"], "default_model");
    }

    #[test]
    fn a_selection_rule_crosses_with_the_provider_state() {
        let state = ProviderState {
            selection: Some(crate::api::ModelSelection::verified_free_only()),
            ..ProviderState::default()
        };
        let json = serde_json::to_value(&state).expect("serializes");
        assert_eq!(json["selection"]["require_verified_free"], true);
        let back: ProviderState = serde_json::from_value(json).expect("deserializes");
        assert_eq!(back.selection, state.selection);

        // An older package that never heard of the field still registers.
        let legacy = serde_json::json!({"readiness": null, "default_model": null,
            "auth_methods": [], "credits_capability": "unavailable"});
        let legacy: ProviderState = serde_json::from_value(legacy).expect("legacy parses");
        assert!(legacy.selection.is_none());
    }

    #[test]
    fn a_provider_error_crosses_intact() {
        let frame = Frame::Error {
            id: 1,
            error: WireError::Provider(ProviderError::Auth {
                message: "no key".to_string(),
            }),
        };
        let line = serde_json::to_string(&frame).unwrap();
        let back: Frame = serde_json::from_str(&line).unwrap();
        let Frame::Error {
            error: WireError::Provider(ProviderError::Auth { message }),
            ..
        } = back
        else {
            panic!("{line}");
        };
        assert_eq!(message, "no key");
    }

    #[test]
    fn a_provider_event_travels_in_one_frame() {
        let frame = Frame::Event {
            id: 4,
            event: ProviderEvent::BlockDelta {
                index: 0,
                kind: crate::api::BlockKind::Text,
                delta: "hi".to_string(),
                partial: std::sync::Arc::new(crate::api::AssistantMessage::pending(
                    crate::api::ApiFormat::OpenAiChatCompletions,
                    crate::api::ProviderId::new("echo"),
                    "one",
                    crate::api::ThinkingLevel::Off,
                )),
            },
        };
        let line = serde_json::to_string(&frame).unwrap();
        assert!(line.contains("block_delta"), "{line}");
        assert!(serde_json::from_str::<Frame>(&line).is_ok());
    }

    #[tokio::test]
    async fn frames_travel_over_a_buffer() {
        let mut buffer: Vec<u8> = Vec::new();
        write_frame(&mut buffer, &Frame::Ready).await.unwrap();
        write_frame(
            &mut buffer,
            &Frame::Reply {
                id: 3,
                reply: Reply::DefaultModel(None),
            },
        )
        .await
        .unwrap();
        let mut reader = tokio::io::BufReader::new(buffer.as_slice());
        assert!(matches!(
            read_frame(&mut reader).await.unwrap(),
            Some(Frame::Ready)
        ));
        assert!(matches!(
            read_frame(&mut reader).await.unwrap(),
            Some(Frame::Reply {
                id: 3,
                reply: Reply::DefaultModel(None)
            })
        ));
        assert!(read_frame(&mut reader).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_line_that_is_not_a_frame_is_reported_with_an_excerpt() {
        let mut reader = tokio::io::BufReader::new("hello there\n".as_bytes());
        let error = read_frame(&mut reader).await.unwrap_err();
        assert!(matches!(error, FrameError::Malformed(_)), "{error}");
    }

    #[tokio::test]
    async fn a_frame_over_the_cap_is_refused() {
        let oversized = vec![b'x'; MAX_FRAME_BYTES + 2];
        let mut reader = tokio::io::BufReader::new(oversized.as_slice());
        let error = read_frame(&mut reader).await.unwrap_err();
        assert!(matches!(error, FrameError::TooLarge { .. }), "{error}");
    }
}
