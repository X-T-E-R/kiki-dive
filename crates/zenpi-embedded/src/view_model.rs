//! Shared, bounded view data for the TUI and headless transports.
//!
//! The agent and provider layers intentionally expose different event types.
//! This module is the small normalization boundary between those layers and a
//! renderer: both transports can carry the same sequence, request, turn, and
//! block associations without sharing a terminal implementation or a network
//! runtime. The existing wire events remain source-compatible; adapters can
//! opt into this model while the protocol migrates incrementally.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{backend::ProviderEvent, core::AgentEvent, render::MarkdownBlock};

/// Version of the normalized view model, independent of the JSONL protocol
/// version. Increment this only when the serialized shape is incompatible.
pub const VIEW_MODEL_VERSION: u16 = 1;
/// Maximum bytes retained by one identifier used for correlation.
pub const MAX_VIEW_ID_BYTES: usize = 128;
/// Maximum bytes retained by one text-bearing field.
pub const MAX_VIEW_TEXT_BYTES: usize = 256 * 1024;
/// Maximum blocks in one message.
pub const MAX_VIEW_BLOCKS: usize = 128;
/// Maximum list items in one list block.
pub const MAX_VIEW_LIST_ITEMS: usize = 128;
/// Defensive upper bound for one serialized event.
pub const MAX_VIEW_EVENT_BYTES: usize = 512 * 1024;

/// Mutable state for one streaming text block. Once completed, the block is
/// immutable and further deltas fail closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamingBlock {
    block_id: String,
    text: String,
    completed: bool,
}

impl StreamingBlock {
    pub fn new(block_id: impl Into<String>) -> Result<Self, ViewModelError> {
        let block_id = block_id.into();
        validate_id(&block_id, "block_id")?;
        Ok(Self {
            block_id,
            text: String::new(),
            completed: false,
        })
    }

    pub fn block_id(&self) -> &str {
        &self.block_id
    }

    pub fn is_completed(&self) -> bool {
        self.completed
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn append(&mut self, delta: &str) -> Result<(), ViewModelError> {
        if self.completed {
            return Err(ViewModelError::Invalid {
                field: "completed streaming block",
            });
        }
        validate_text(delta, "text delta")?;
        let next_len = self.text.len().saturating_add(delta.len());
        if next_len > MAX_VIEW_TEXT_BYTES {
            return Err(ViewModelError::TooLarge {
                field: "streaming block text",
                max: MAX_VIEW_TEXT_BYTES,
            });
        }
        self.text.push_str(delta);
        Ok(())
    }

    pub fn complete(&mut self, final_text: Option<&str>) -> Result<ViewBlock, ViewModelError> {
        if self.completed {
            return Err(ViewModelError::Invalid {
                field: "completed streaming block",
            });
        }
        if let Some(final_text) = final_text {
            validate_text(final_text, "completed block text")?;
            if final_text.len() > MAX_VIEW_TEXT_BYTES {
                return Err(ViewModelError::TooLarge {
                    field: "completed block text",
                    max: MAX_VIEW_TEXT_BYTES,
                });
            }
            self.text.clear();
            self.text.push_str(final_text);
        }
        self.completed = true;
        Ok(ViewBlock::Paragraph {
            text: self.text.clone(),
        })
    }
}

/// Validation and bounded-buffer failures at the view-model boundary.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ViewModelError {
    #[error("{field} is empty")]
    Empty { field: &'static str },
    #[error("{field} exceeds {max} bytes")]
    TooLarge { field: &'static str, max: usize },
    #[error("{field} contains a control character")]
    ControlCharacter { field: &'static str },
    #[error("{field} is invalid")]
    Invalid { field: &'static str },
    #[error("{field} requires a turn_id association")]
    MissingTurn { field: &'static str },
    #[error("{field} requires a block_id association")]
    MissingBlock { field: &'static str },
    #[error("serialized event exceeds {max} bytes")]
    EventTooLarge { max: usize },
    #[error("view model serialization failed: {0}")]
    Serialization(String),
}

/// Maximum bytes accepted for one zone-scoped model identity.
pub const MAX_ZONE_MODEL_BYTES: usize = 256;

/// A TUI region that owns a model choice and a concurrency quota (ZS1-152).
///
/// The top-left discussion conversation and the lower-left arch master-session
/// console may each select independent models, but both are single-concurrency:
/// the discussion lane is a resident conversation and the arch lane multiplexes
/// one master turn (a steering instruction joins the active turn instead of
/// forking a second worker). The real parallel work is done by the project's
/// background worker pool, whose size is defined by the active project and its
/// layer-2 workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Zone {
    /// The top-left resident discussion conversation (ZS1-147).
    Discussion,
    /// The lower-left master-session arch console (ZS1-148).
    Arch,
    /// The project-defined background worker pool.
    Worker,
}

impl Zone {
    pub const ALL: [Zone; 3] = [Zone::Discussion, Zone::Arch, Zone::Worker];

    /// Stable storage and wire key.
    pub const fn key(self) -> &'static str {
        match self {
            Zone::Discussion => "discussion",
            Zone::Arch => "arch",
            Zone::Worker => "worker",
        }
    }

    /// Zones that expose an independent model selection. Workers run the
    /// project's model; they do not select their own.
    pub const fn selects_model(self) -> bool {
        matches!(self, Zone::Discussion | Zone::Arch)
    }

    /// Concurrency quota for this zone. Discussion and arch are always single
    /// concurrency; the worker pool runs at the project-defined count, which is
    /// clamped to at least one so a zero value can never disable all work.
    pub const fn concurrency(self, project_workers: u32) -> u32 {
        match self {
            Zone::Discussion | Zone::Arch => 1,
            Zone::Worker => {
                if project_workers == 0 {
                    1
                } else {
                    project_workers
                }
            }
        }
    }
}

/// Durable per-zone model selections. Discussion and arch may override the
/// global model; the worker pool always uses the global fallback (ZS1-152).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZoneModels {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discussion: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
}

impl ZoneModels {
    /// Stored model for a zone. `Worker` never stores a model.
    pub fn get(&self, zone: Zone) -> Option<&str> {
        match zone {
            Zone::Discussion => self.discussion.as_deref(),
            Zone::Arch => self.arch.as_deref(),
            Zone::Worker => None,
        }
    }

    /// Replace the stored model for a model-selecting zone. Passing `None`
    /// clears the override so the zone falls back to the global model. Worker is
    /// rejected because workers do not own a model choice.
    pub fn set(&mut self, zone: Zone, model: Option<String>) -> Result<(), ViewModelError> {
        if !zone.selects_model() {
            return Err(ViewModelError::Invalid {
                field: "zone model owner",
            });
        }
        if let Some(model) = model {
            validate_zone_model(&model)?;
            match zone {
                Zone::Discussion => self.discussion = Some(model),
                Zone::Arch => self.arch = Some(model),
                Zone::Worker => unreachable!("worker model rejected above"),
            }
        } else {
            match zone {
                Zone::Discussion => self.discussion = None,
                Zone::Arch => self.arch = None,
                Zone::Worker => unreachable!("worker model rejected above"),
            }
        }
        Ok(())
    }

    /// Effective model for a zone: an explicit zone choice wins, otherwise the
    /// global model is used. Workers always resolve to the global model.
    pub fn effective<'a>(&'a self, zone: Zone, global: Option<&'a str>) -> Option<&'a str> {
        if zone.selects_model() {
            self.get(zone).or(global)
        } else {
            global
        }
    }

    pub fn is_empty(&self) -> bool {
        self.discussion.is_none() && self.arch.is_none()
    }

    /// Validate every stored override. Control characters, blank identities and
    /// oversized identities fail closed instead of being truncated.
    pub fn validate(&self) -> Result<(), ViewModelError> {
        if let Some(model) = self.discussion.as_deref() {
            validate_zone_model(model)?;
        }
        if let Some(model) = self.arch.as_deref() {
            validate_zone_model(model)?;
        }
        Ok(())
    }
}

fn validate_zone_model(model: &str) -> Result<(), ViewModelError> {
    if model.trim().is_empty() {
        return Err(ViewModelError::Empty {
            field: "zone model",
        });
    }
    if model.len() > MAX_ZONE_MODEL_BYTES {
        return Err(ViewModelError::TooLarge {
            field: "zone model",
            max: MAX_ZONE_MODEL_BYTES,
        });
    }
    if model.chars().any(char::is_control) {
        return Err(ViewModelError::ControlCharacter {
            field: "zone model",
        });
    }
    Ok(())
}

/// The conversation role associated with a group of blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewRole {
    User,
    Assistant,
    Tool,
    System,
    Error,
}

/// Normalized status for a tool invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

/// State of an approval request as it appears in a view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalState {
    Pending,
    Allowed,
    Denied,
}

/// A bounded, renderer-neutral block. It intentionally contains no Ratatui
/// types and no provider-specific response object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ViewBlock {
    /// Literal text, used for prompts, tool output, and unknown syntax.
    PlainText {
        text: String,
    },
    /// Text that may be passed through the simple Markdown renderer.
    Paragraph {
        text: String,
    },
    Heading {
        level: u8,
        text: String,
    },
    /// A list is kept as one block so folding and replay do not depend on
    /// terminal line wrapping.
    List {
        ordered: bool,
        items: Vec<String>,
    },
    Quote {
        text: String,
    },
    Code {
        language: Option<String>,
        text: String,
    },
    /// A bounded unified patch. The renderer may split this into hunks later.
    Diff {
        path: Option<String>,
        patch: String,
    },
    ToolStatus {
        call_id: String,
        name: String,
        status: ToolStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
    },
    Approval {
        approval_id: String,
        tool: String,
        arguments: String,
        state: ApprovalState,
    },
    Error {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        message: String,
        retryable: bool,
    },
    Rule,
}

impl ViewBlock {
    /// Redact credentials before a block crosses a host or transport boundary.
    /// Structural fields remain typed while all user/provider text uses the
    /// shared security policy.
    pub fn redacted(&self) -> Self {
        use crate::security::redact_text;
        match self {
            Self::PlainText { text } => Self::PlainText {
                text: redact_text(text, &[]),
            },
            Self::Paragraph { text } => Self::Paragraph {
                text: redact_text(text, &[]),
            },
            Self::Heading { level, text } => Self::Heading {
                level: *level,
                text: redact_text(text, &[]),
            },
            Self::Quote { text } => Self::Quote {
                text: redact_text(text, &[]),
            },
            Self::List { ordered, items } => Self::List {
                ordered: *ordered,
                items: items.iter().map(|item| redact_text(item, &[])).collect(),
            },
            Self::Code { language, text } => Self::Code {
                language: language.clone(),
                text: redact_text(text, &[]),
            },
            Self::Diff { path, patch } => Self::Diff {
                path: path.clone(),
                patch: redact_text(patch, &[]),
            },
            Self::ToolStatus {
                call_id,
                name,
                status,
                output,
            } => Self::ToolStatus {
                call_id: call_id.clone(),
                name: name.clone(),
                status: *status,
                output: output.as_deref().map(|value| redact_text(value, &[])),
            },
            Self::Approval {
                approval_id,
                tool,
                arguments,
                state,
            } => Self::Approval {
                approval_id: approval_id.clone(),
                tool: tool.clone(),
                arguments: redact_text(arguments, &[]),
                state: *state,
            },
            Self::Error {
                code,
                message,
                retryable,
            } => Self::Error {
                code: code.clone(),
                message: redact_text(message, &[]),
                retryable: *retryable,
            },
            Self::Rule => Self::Rule,
        }
    }

    /// Validate bounds and terminal-safe text for one block.
    pub fn validate(&self) -> Result<(), ViewModelError> {
        match self {
            Self::PlainText { text } | Self::Paragraph { text } | Self::Quote { text } => {
                validate_text(text, "block text")
            }
            Self::Heading { level, text } => {
                if !(1..=6).contains(level) {
                    return Err(ViewModelError::Invalid {
                        field: "heading level",
                    });
                }
                validate_text(text, "heading text")
            }
            Self::List { items, .. } => {
                if items.is_empty() {
                    return Err(ViewModelError::Empty {
                        field: "list items",
                    });
                }
                if items.len() > MAX_VIEW_LIST_ITEMS {
                    return Err(ViewModelError::TooLarge {
                        field: "list items",
                        max: MAX_VIEW_LIST_ITEMS,
                    });
                }
                for item in items {
                    validate_text(item, "list item")?;
                }
                Ok(())
            }
            Self::Code { language, text } => {
                if let Some(language) = language {
                    validate_token(language, "code language", 64)?;
                }
                validate_text(text, "code text")
            }
            Self::Diff { path, patch } => {
                if let Some(path) = path {
                    validate_token(path, "diff path", 4 * 1024)?;
                }
                validate_text(patch, "diff patch")
            }
            Self::ToolStatus {
                call_id,
                name,
                output,
                ..
            } => {
                validate_id(call_id, "tool call_id")?;
                validate_token(name, "tool name", MAX_VIEW_ID_BYTES)?;
                if let Some(output) = output {
                    validate_text(output, "tool output")?;
                }
                Ok(())
            }
            Self::Approval {
                approval_id,
                tool,
                arguments,
                ..
            } => {
                validate_id(approval_id, "approval_id")?;
                validate_token(tool, "approval tool", MAX_VIEW_ID_BYTES)?;
                validate_text(arguments, "approval arguments")
            }
            Self::Error { code, message, .. } => {
                if let Some(code) = code {
                    validate_token(code, "error code", MAX_VIEW_ID_BYTES)?;
                }
                validate_text(message, "error message")
            }
            Self::Rule => Ok(()),
        }
    }

    /// Return the stable block discriminator used by renderers and tests.
    pub const fn kind(&self) -> ViewBlockKind {
        match self {
            Self::PlainText { .. } => ViewBlockKind::PlainText,
            Self::Paragraph { .. } => ViewBlockKind::Paragraph,
            Self::Heading { .. } => ViewBlockKind::Heading,
            Self::List { .. } => ViewBlockKind::List,
            Self::Quote { .. } => ViewBlockKind::Quote,
            Self::Code { .. } => ViewBlockKind::Code,
            Self::Diff { .. } => ViewBlockKind::Diff,
            Self::ToolStatus { .. } => ViewBlockKind::ToolStatus,
            Self::Approval { .. } => ViewBlockKind::Approval,
            Self::Error { .. } => ViewBlockKind::Error,
            Self::Rule => ViewBlockKind::Rule,
        }
    }

    /// Convert one parsed Markdown block without introducing a parser into
    /// either transport.
    pub fn from_markdown(block: &MarkdownBlock) -> Result<Self, ViewModelError> {
        let result = match block {
            MarkdownBlock::Paragraph(text) => Self::Paragraph { text: text.clone() },
            MarkdownBlock::Heading { level, text } => Self::Heading {
                level: *level,
                text: text.clone(),
            },
            MarkdownBlock::Code { language, text } => Self::Code {
                language: language.clone(),
                text: text.clone(),
            },
            MarkdownBlock::Quote(text) => Self::Quote { text: text.clone() },
            MarkdownBlock::ListItem { ordered, text, .. } => Self::List {
                ordered: *ordered,
                items: vec![text.clone()],
            },
            MarkdownBlock::Rule => Self::Rule,
        };
        result.validate()?;
        Ok(result)
    }

    /// Parse and normalize the bounded Markdown subset used by the TUI.
    pub fn from_markdown_text(text: &str) -> Result<Vec<Self>, ViewModelError> {
        let blocks = crate::render::parse_markdown(text);
        if blocks.len() > MAX_VIEW_BLOCKS {
            return Err(ViewModelError::TooLarge {
                field: "message blocks",
                max: MAX_VIEW_BLOCKS,
            });
        }
        blocks.iter().map(Self::from_markdown).collect()
    }
}

/// Stable discriminant for block consumers that do not need to match fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewBlockKind {
    PlainText,
    Paragraph,
    Heading,
    List,
    Quote,
    Code,
    Diff,
    ToolStatus,
    Approval,
    Error,
    Rule,
}

/// A conversation message represented as bounded blocks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewMessage {
    pub role: ViewRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub blocks: Vec<ViewBlock>,
}

impl ViewMessage {
    pub fn new(
        role: ViewRole,
        turn_id: Option<String>,
        blocks: Vec<ViewBlock>,
    ) -> Result<Self, ViewModelError> {
        let message = Self {
            role,
            turn_id,
            blocks,
        };
        message.validate()?;
        Ok(message)
    }

    pub fn from_markdown(
        role: ViewRole,
        turn_id: Option<String>,
        text: &str,
    ) -> Result<Self, ViewModelError> {
        Self::new(role, turn_id, ViewBlock::from_markdown_text(text)?)
    }

    pub fn validate(&self) -> Result<(), ViewModelError> {
        if let Some(turn_id) = &self.turn_id {
            validate_id(turn_id, "message turn_id")?;
        }
        if self.blocks.is_empty() {
            return Err(ViewModelError::Empty {
                field: "message blocks",
            });
        }
        if self.blocks.len() > MAX_VIEW_BLOCKS {
            return Err(ViewModelError::TooLarge {
                field: "message blocks",
                max: MAX_VIEW_BLOCKS,
            });
        }
        for block in &self.blocks {
            block.validate()?;
        }
        Ok(())
    }
}

/// Maximum bytes accepted for the inline, editable Goal field shown in the
/// left-hand discussion group.  A Goal is a single label, not a document, so
/// the bound is intentionally much smaller than a message body.
pub const MAX_GOAL_EDIT_BYTES: usize = 4 * 1024;

/// Bounded editing buffer for the inline Goal field of the discussion group.
///
/// The Goal lives beside the conversation and prompt, but it is still user
/// input: it must be validated and bounded before it can be persisted by a
/// domain owner.  Keeping the buffer here (rather than in the renderer) lets
/// the TUI and a future headless host share exactly the same admission rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalEdit {
    text: String,
}

impl GoalEdit {
    /// Begin editing an existing Goal value.  The seed may be empty.
    pub fn begin(initial: impl Into<String>) -> Result<Self, ViewModelError> {
        let mut edit = Self {
            text: String::new(),
        };
        edit.replace(initial.into())?;
        Ok(edit)
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty()
    }

    /// Replace the whole buffer with validated, single-line text.
    pub fn replace(&mut self, next: impl Into<String>) -> Result<(), ViewModelError> {
        let next = next.into();
        if next.len() > MAX_GOAL_EDIT_BYTES {
            return Err(ViewModelError::TooLarge {
                field: "goal text",
                max: MAX_GOAL_EDIT_BYTES,
            });
        }
        if next.chars().any(char::is_control) {
            return Err(ViewModelError::ControlCharacter { field: "goal text" });
        }
        self.text.clear();
        self.text.push_str(&next);
        Ok(())
    }

    /// Append one printable character while preserving the byte bound.
    pub fn push_char(&mut self, character: char) -> Result<(), ViewModelError> {
        if character.is_control() {
            return Err(ViewModelError::ControlCharacter { field: "goal text" });
        }
        if self.text.len().saturating_add(character.len_utf8()) > MAX_GOAL_EDIT_BYTES {
            return Err(ViewModelError::TooLarge {
                field: "goal text",
                max: MAX_GOAL_EDIT_BYTES,
            });
        }
        self.text.push(character);
        Ok(())
    }

    /// Remove the final character.  Returns whether anything changed.
    pub fn pop_char(&mut self) -> bool {
        self.text.pop().is_some()
    }

    /// Trim and return the committed Goal, rejecting an empty value.
    pub fn commit(&self) -> Result<String, ViewModelError> {
        let trimmed = self.text.trim();
        if trimmed.is_empty() {
            return Err(ViewModelError::Empty { field: "goal text" });
        }
        Ok(trimmed.to_owned())
    }
}

/// Admission mode normalized from the core protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewTurnMode {
    StartOrSteer,
    StartIfIdle,
    Steer,
}

/// Reasons an input request did not reach the backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewRejection {
    EmptyInput,
    NotIdle,
    NoActiveTurn,
    ExpectedTurnMismatch,
    ActiveTurnNotSteerable,
    Closed,
    Invalid,
}

/// Stream whose bounded mailbox reported dropped records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewStream {
    Provider,
    Agent,
    Terminal,
    Control,
}

/// Normalized lifecycle payload. The envelope below supplies ordering and
/// association; this enum carries only typed, bounded content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ViewEventKind {
    RequestAccepted {
        mode: ViewTurnMode,
    },
    RequestRejected {
        reason: ViewRejection,
    },
    TurnStarted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    TextDelta {
        delta: String,
    },
    ReasoningDelta {
        delta: String,
    },
    Block {
        block: ViewBlock,
    },
    ToolStarted {
        call_id: String,
        name: String,
    },
    ToolCallDelta {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        arguments_delta: String,
    },
    ToolCallReady {
        call_id: String,
        name: String,
        arguments: String,
    },
    ToolFinished {
        call_id: String,
        status: ToolStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
    },
    ApprovalRequired {
        approval_id: String,
        tool: String,
        arguments: String,
    },
    ApprovalResolved {
        approval_id: String,
        state: ApprovalState,
    },
    Usage {
        input_tokens: u64,
        output_tokens: u64,
        total_tokens: u64,
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        cache_read_tokens: u64,
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        cache_write_tokens: u64,
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        reasoning_tokens: u64,
    },
    Handoff {
        handoff_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<String>,
    },
    Warning {
        message: String,
    },
    TurnCompleted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    TurnFailed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        message: String,
        retryable: bool,
    },
    TurnCancelled {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Dropped {
        stream: ViewStream,
        count: u64,
    },
    Closed,
}

impl ViewEventKind {
    pub fn validate(&self) -> Result<(), ViewModelError> {
        match self {
            Self::RequestAccepted { .. }
            | Self::RequestRejected { .. }
            | Self::Usage { .. }
            | Self::Closed => Ok(()),
            Self::TurnStarted { response_id, model }
            | Self::TurnCompleted { response_id, model } => {
                validate_optional_id(response_id, "response_id")?;
                if let Some(model) = model {
                    validate_token(model, "model", MAX_VIEW_ID_BYTES)?;
                }
                Ok(())
            }
            Self::TextDelta { delta } => validate_text(delta, "text delta"),
            Self::ReasoningDelta { delta } => validate_text(delta, "reasoning delta"),
            Self::Block { block } => block.validate(),
            Self::ToolStarted { call_id, name } => {
                validate_id(call_id, "tool call_id")?;
                validate_token(name, "tool name", MAX_VIEW_ID_BYTES)
            }
            Self::ToolCallDelta {
                call_id,
                name,
                arguments_delta,
            } => {
                validate_optional_id(call_id, "tool call_id")?;
                if let Some(name) = name {
                    validate_token(name, "tool name", MAX_VIEW_ID_BYTES)?;
                }
                validate_text(arguments_delta, "tool arguments delta")
            }
            Self::ToolCallReady {
                call_id,
                name,
                arguments,
            } => {
                validate_id(call_id, "tool call_id")?;
                validate_token(name, "tool name", MAX_VIEW_ID_BYTES)?;
                validate_text(arguments, "tool arguments")
            }
            Self::ToolFinished {
                call_id, output, ..
            } => {
                validate_id(call_id, "tool call_id")?;
                if let Some(output) = output {
                    validate_text(output, "tool output")?;
                }
                Ok(())
            }
            Self::ApprovalRequired {
                approval_id,
                tool,
                arguments,
            } => {
                validate_id(approval_id, "approval_id")?;
                validate_token(tool, "approval tool", MAX_VIEW_ID_BYTES)?;
                validate_text(arguments, "approval arguments")
            }
            Self::ApprovalResolved { approval_id, .. } => validate_id(approval_id, "approval_id"),
            Self::Handoff { handoff_id, to } => {
                validate_id(handoff_id, "handoff_id")?;
                validate_optional_id(to, "handoff target")
            }
            Self::Warning { message } => validate_text(message, "warning message"),
            Self::TurnFailed { code, message, .. } => {
                validate_optional_id(code, "error code")?;
                validate_text(message, "error message")
            }
            Self::TurnCancelled { reason } => validate_optional_text(reason, "cancel reason"),
            Self::Dropped { count, .. } => {
                if *count == 0 {
                    return Err(ViewModelError::Invalid {
                        field: "drop count",
                    });
                }
                Ok(())
            }
        }
    }

    fn requires_turn_id(&self) -> bool {
        matches!(
            self,
            Self::RequestAccepted { .. }
                | Self::TurnStarted { .. }
                | Self::TextDelta { .. }
                | Self::ReasoningDelta { .. }
                | Self::Block { .. }
                | Self::ToolStarted { .. }
                | Self::ToolCallDelta { .. }
                | Self::ToolCallReady { .. }
                | Self::ToolFinished { .. }
                | Self::ApprovalRequired { .. }
                | Self::ApprovalResolved { .. }
                | Self::TurnCompleted { .. }
        )
    }

    fn requires_block_id(&self) -> bool {
        matches!(
            self,
            Self::TextDelta { .. } | Self::ReasoningDelta { .. } | Self::Block { .. }
        )
    }
}

/// Ordered event envelope shared by headless replay and TUI adapters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewEvent {
    #[serde(default = "default_view_model_version")]
    pub schema_version: u16,
    pub sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_id: Option<String>,
    #[serde(flatten)]
    pub event: ViewEventKind,
}

impl ViewEvent {
    pub fn new(sequence: u64, event: ViewEventKind) -> Result<Self, ViewModelError> {
        Self::with_context(sequence, None, None, None, event)
    }

    pub fn with_context(
        sequence: u64,
        request_id: Option<String>,
        turn_id: Option<String>,
        block_id: Option<String>,
        event: ViewEventKind,
    ) -> Result<Self, ViewModelError> {
        let value = Self {
            schema_version: VIEW_MODEL_VERSION,
            sequence,
            request_id,
            turn_id,
            block_id,
            event,
        };
        value.validate()?;
        Ok(value)
    }

    pub fn validate(&self) -> Result<(), ViewModelError> {
        if self.schema_version != VIEW_MODEL_VERSION {
            return Err(ViewModelError::Invalid {
                field: "view model schema_version",
            });
        }
        validate_optional_id(&self.request_id, "request_id")?;
        validate_optional_id(&self.turn_id, "turn_id")?;
        validate_optional_id(&self.block_id, "block_id")?;
        self.event.validate()?;
        if self.event.requires_turn_id() && self.turn_id.is_none() {
            return Err(ViewModelError::MissingTurn { field: "event" });
        }
        if self.event.requires_block_id() && self.block_id.is_none() {
            return Err(ViewModelError::MissingBlock { field: "event" });
        }
        let bytes = self.encoded_len()?;
        if bytes > MAX_VIEW_EVENT_BYTES {
            return Err(ViewModelError::EventTooLarge {
                max: MAX_VIEW_EVENT_BYTES,
            });
        }
        Ok(())
    }

    pub fn encoded_len(&self) -> Result<usize, ViewModelError> {
        serde_json::to_vec(self)
            .map(|value| value.len())
            .map_err(|error| ViewModelError::Serialization(error.to_string()))
    }

    pub fn from_agent_event(
        sequence: u64,
        request_id: Option<String>,
        source: &AgentEvent,
    ) -> Result<Self, ViewModelError> {
        match source {
            AgentEvent::TurnAccepted { turn_id, mode } => Self::with_context(
                sequence,
                request_id,
                Some(turn_id.clone()),
                None,
                ViewEventKind::RequestAccepted {
                    mode: (*mode).into(),
                },
            ),
            AgentEvent::TurnRejected { reason } => Self::with_context(
                sequence,
                request_id,
                None,
                None,
                ViewEventKind::RequestRejected {
                    reason: (*reason).into(),
                },
            ),
            AgentEvent::AssistantMessage { turn_id, content } => Self::with_context(
                sequence,
                request_id,
                Some(turn_id.clone()),
                Some(default_block_id(turn_id, "assistant")),
                ViewEventKind::Block {
                    block: ViewBlock::Paragraph {
                        text: content.clone(),
                    },
                },
            ),
            AgentEvent::Handoff { handoff_id, to } => Self::with_context(
                sequence,
                request_id,
                None,
                None,
                ViewEventKind::Handoff {
                    handoff_id: handoff_id.clone(),
                    to: to.clone(),
                },
            ),
            AgentEvent::ToolCall {
                turn_id,
                call_id,
                tool,
            } => Self::with_context(
                sequence,
                request_id,
                Some(turn_id.clone()),
                None,
                ViewEventKind::ToolStarted {
                    call_id: call_id.clone(),
                    name: tool.clone(),
                },
            ),
            AgentEvent::ToolProgress { turn_id, progress } => {
                use sha2::{Digest, Sha256};
                let mut hash = Sha256::new();
                hash.update(turn_id.as_bytes());
                hash.update([0]);
                hash.update(progress.call_id.as_bytes());
                hash.update([match progress.stream {
                    crate::tool_output::OutputStream::Stdout => 0,
                    crate::tool_output::OutputStream::Stderr => 1,
                }]);
                Self::with_context(
                    sequence,
                    request_id,
                    Some(turn_id.clone()),
                    Some(format!("output-{:x}", hash.finalize())),
                    progress.canonical_kind(),
                )
            }
            AgentEvent::ToolResult {
                turn_id,
                call_id,
                success,
            } => Self::with_context(
                sequence,
                request_id,
                Some(turn_id.clone()),
                None,
                ViewEventKind::ToolFinished {
                    call_id: call_id.clone(),
                    status: if *success {
                        ToolStatus::Succeeded
                    } else {
                        ToolStatus::Failed
                    },
                    output: None,
                },
            ),
            AgentEvent::Provider { turn_id, event } => {
                Self::from_provider_event(sequence, request_id, Some(turn_id), None, event)
            }
            AgentEvent::Error { message } => Self::with_context(
                sequence,
                request_id,
                None,
                None,
                ViewEventKind::TurnFailed {
                    code: None,
                    message: message.clone(),
                    retryable: false,
                },
            ),
            AgentEvent::Warning { message } => Self::with_context(
                sequence,
                request_id,
                None,
                None,
                ViewEventKind::Warning {
                    message: message.clone(),
                },
            ),
        }
    }

    pub fn from_provider_event(
        sequence: u64,
        request_id: Option<String>,
        turn_id: Option<&str>,
        block_id: Option<&str>,
        source: &ProviderEvent,
    ) -> Result<Self, ViewModelError> {
        let turn_id = turn_id.map(str::to_owned);
        let content_event = matches!(
            source,
            ProviderEvent::TextDelta { .. }
                | ProviderEvent::TextDone { .. }
                | ProviderEvent::Refusal { .. }
        );
        let block_id = if matches!(source, ProviderEvent::ReasoningDelta { .. }) {
            turn_id
                .as_deref()
                .map(|id| default_block_id(id, "reasoning"))
        } else {
            block_id.map(str::to_owned).or_else(|| {
                content_event
                    .then(|| {
                        turn_id
                            .as_deref()
                            .map(|id| default_block_id(id, "assistant"))
                    })
                    .flatten()
            })
        };
        let event = match source {
            ProviderEvent::ResponseCreated { response_id, model } => ViewEventKind::TurnStarted {
                response_id: response_id.clone(),
                model: model.clone(),
            },
            ProviderEvent::TextDelta { delta } => ViewEventKind::TextDelta {
                delta: delta.clone(),
            },
            ProviderEvent::ReasoningDelta { delta } => ViewEventKind::ReasoningDelta {
                delta: delta.clone(),
            },
            ProviderEvent::TextDone { text } => ViewEventKind::Block {
                block: ViewBlock::Paragraph { text: text.clone() },
            },
            ProviderEvent::Refusal { text } => ViewEventKind::Block {
                block: ViewBlock::Error {
                    code: Some("refusal".into()),
                    message: text.clone(),
                    retryable: false,
                },
            },
            ProviderEvent::ToolCallDelta {
                call_id,
                name,
                arguments_delta,
            } => ViewEventKind::ToolCallDelta {
                call_id: call_id.clone(),
                name: name.clone(),
                arguments_delta: arguments_delta.clone(),
            },
            ProviderEvent::ToolCallReady {
                call_id,
                name,
                arguments,
            } => ViewEventKind::ToolCallReady {
                call_id: call_id.clone(),
                name: name.clone(),
                arguments: serde_json::to_string(arguments)
                    .map_err(|error| ViewModelError::Serialization(error.to_string()))?,
            },
            ProviderEvent::ToolCallDone { call } => ViewEventKind::ToolCallReady {
                call_id: call.id.clone(),
                name: call.name.clone(),
                arguments: serde_json::to_string(&call.arguments)
                    .map_err(|error| ViewModelError::Serialization(error.to_string()))?,
            },
            ProviderEvent::Usage { usage } => ViewEventKind::Usage {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                total_tokens: usage.total_tokens,
                cache_read_tokens: usage.cache_read_tokens,
                cache_write_tokens: usage.cache_write_tokens,
                reasoning_tokens: usage.reasoning_tokens,
            },
            ProviderEvent::Warning { message } => ViewEventKind::Warning {
                message: message.clone(),
            },
            ProviderEvent::Completed { response_id, model } => ViewEventKind::TurnCompleted {
                response_id: response_id.clone(),
                model: model.clone(),
            },
            ProviderEvent::Failed { message, retryable } => ViewEventKind::TurnFailed {
                code: Some("provider_failed".into()),
                message: message.clone(),
                retryable: *retryable,
            },
        };
        Self::with_context(sequence, request_id, turn_id, block_id, event)
    }
}

impl From<crate::protocol::TurnMode> for ViewTurnMode {
    fn from(value: crate::protocol::TurnMode) -> Self {
        match value {
            crate::protocol::TurnMode::StartOrSteer => Self::StartOrSteer,
            crate::protocol::TurnMode::StartIfIdle => Self::StartIfIdle,
            crate::protocol::TurnMode::Steer => Self::Steer,
        }
    }
}

impl From<crate::core::NotSubmittedReason> for ViewRejection {
    fn from(value: crate::core::NotSubmittedReason) -> Self {
        match value {
            crate::core::NotSubmittedReason::EmptyInput => Self::EmptyInput,
            crate::core::NotSubmittedReason::NotIdle => Self::NotIdle,
            crate::core::NotSubmittedReason::NoActiveTurn => Self::NoActiveTurn,
            crate::core::NotSubmittedReason::ExpectedTurnMismatch => Self::ExpectedTurnMismatch,
            crate::core::NotSubmittedReason::ActiveTurnNotSteerable => Self::ActiveTurnNotSteerable,
        }
    }
}

fn default_view_model_version() -> u16 {
    VIEW_MODEL_VERSION
}

fn default_block_id(turn_id: &str, suffix: &str) -> String {
    // Both inputs are validated by the caller; this deterministic key keeps
    // streaming deltas and their completed block associated across transports.
    let suffix = format!(":{suffix}");
    let max_prefix = MAX_VIEW_ID_BYTES.saturating_sub(suffix.len());
    let mut end = turn_id.len().min(max_prefix);
    while end > 0 && !turn_id.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &turn_id[..end], suffix)
}

fn validate_id(value: &str, field: &'static str) -> Result<(), ViewModelError> {
    validate_token(value, field, MAX_VIEW_ID_BYTES)
}

fn validate_optional_id(value: &Option<String>, field: &'static str) -> Result<(), ViewModelError> {
    if let Some(value) = value {
        validate_id(value, field)?;
    }
    Ok(())
}

fn validate_optional_text(
    value: &Option<String>,
    field: &'static str,
) -> Result<(), ViewModelError> {
    if let Some(value) = value {
        validate_text(value, field)?;
    }
    Ok(())
}

fn validate_token(value: &str, field: &'static str, max: usize) -> Result<(), ViewModelError> {
    if value.trim().is_empty() {
        return Err(ViewModelError::Empty { field });
    }
    if value.len() > max {
        return Err(ViewModelError::TooLarge { field, max });
    }
    if value.chars().any(char::is_control) {
        return Err(ViewModelError::ControlCharacter { field });
    }
    Ok(())
}

fn validate_text(value: &str, field: &'static str) -> Result<(), ViewModelError> {
    if value.len() > MAX_VIEW_TEXT_BYTES {
        return Err(ViewModelError::TooLarge {
            field,
            max: MAX_VIEW_TEXT_BYTES,
        });
    }
    if value
        .chars()
        .any(|character| character.is_control() && !matches!(character, '\n' | '\r' | '\t'))
    {
        return Err(ViewModelError::ControlCharacter { field });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// ZPT-004: transport-agnostic synergy view state projection.
//
// Carries page mode, active preset, headless agent graph, remote host summary
// rows, optional disconnect recovery checkpoint, and hot-CWD preview trigger
// without importing any terminal or SSH transport implementation.
// ---------------------------------------------------------------------------

/// Upper bound on remote host summaries retained in [`SynergyViewProjection`].
pub const MAX_SYNERGY_REMOTE_HOSTS: usize = 64;
/// Upper bound on bytes retained by `active_cwd` and `hot_cwd_preview`.
pub const MAX_SYNERGY_CWD_BYTES: usize = 4 * 1024;

/// Bounded, renderer-neutral synergy shell projection shared across TUI and
/// headless views.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SynergyViewProjection {
    #[serde(default)]
    pub mode: crate::synergy::bento::PageViewMode,
    #[serde(default = "default_synergy_preset")]
    pub preset: crate::synergy::bento::PresetKind,
    #[serde(default)]
    pub agent_graph: crate::synergy::agent_graph::AgentGraphSnapshot,
    #[serde(default)]
    pub remote_hosts: Vec<crate::synergy::RemoteHostSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_snapshot: Option<crate::synergy::SessionRecoverySnapshot>,
    #[serde(default)]
    pub active_cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hot_cwd_preview: Option<String>,
}

const fn default_synergy_preset() -> crate::synergy::bento::PresetKind {
    crate::synergy::bento::PresetKind::Project
}

impl Default for SynergyViewProjection {
    fn default() -> Self {
        Self {
            mode: crate::synergy::bento::PageViewMode::Preset,
            preset: default_synergy_preset(),
            agent_graph: crate::synergy::agent_graph::AgentGraphSnapshot::default(),
            remote_hosts: Vec::new(),
            recovery_snapshot: None,
            active_cwd: String::new(),
            hot_cwd_preview: None,
        }
    }
}

impl SynergyViewProjection {
    /// Validate bounds, control-character safety, and nested schema versions.
    pub fn validate(&self) -> Result<(), ViewModelError> {
        if self.agent_graph.schema_version
            != crate::synergy::agent_graph::AGENT_GRAPH_SCHEMA_VERSION
        {
            return Err(ViewModelError::Invalid {
                field: "agent_graph.schema_version",
            });
        }
        if self.remote_hosts.len() > MAX_SYNERGY_REMOTE_HOSTS {
            return Err(ViewModelError::TooLarge {
                field: "remote_hosts",
                max: MAX_SYNERGY_REMOTE_HOSTS,
            });
        }
        for host in &self.remote_hosts {
            validate_id(&host.id, "remote_host.id")?;
            validate_token(&host.alias, "remote_host.alias", MAX_VIEW_ID_BYTES)?;
            validate_token(&host.host, "remote_host.host", MAX_VIEW_ID_BYTES)?;
            if let Some(err) = &host.last_error {
                validate_text(err, "remote_host.last_error")?;
            }
        }
        if let Some(recovery) = &self.recovery_snapshot {
            recovery.validate().map_err(|_| ViewModelError::Invalid {
                field: "recovery_snapshot",
            })?;
        }
        validate_synergy_cwd(&self.active_cwd, "active_cwd")?;
        if let Some(preview) = &self.hot_cwd_preview {
            validate_synergy_cwd(preview, "hot_cwd_preview")?;
        }
        Ok(())
    }

    pub fn set_mode(&mut self, mode: crate::synergy::bento::PageViewMode) {
        self.mode = mode;
    }

    pub fn set_preset(&mut self, preset: crate::synergy::bento::PresetKind) {
        self.preset = preset;
    }

    pub fn set_agent_graph(&mut self, snapshot: crate::synergy::agent_graph::AgentGraphSnapshot) {
        self.agent_graph = snapshot;
    }

    pub fn set_remote_hosts(
        &mut self,
        hosts: Vec<crate::synergy::RemoteHostSummary>,
    ) -> Result<(), ViewModelError> {
        if hosts.len() > MAX_SYNERGY_REMOTE_HOSTS {
            return Err(ViewModelError::TooLarge {
                field: "remote_hosts",
                max: MAX_SYNERGY_REMOTE_HOSTS,
            });
        }
        for host in &hosts {
            validate_id(&host.id, "remote_host.id")?;
            validate_token(&host.alias, "remote_host.alias", MAX_VIEW_ID_BYTES)?;
            validate_token(&host.host, "remote_host.host", MAX_VIEW_ID_BYTES)?;
            if let Some(err) = &host.last_error {
                validate_text(err, "remote_host.last_error")?;
            }
        }
        self.remote_hosts = hosts;
        Ok(())
    }

    pub fn set_recovery_snapshot(
        &mut self,
        snapshot: Option<crate::synergy::SessionRecoverySnapshot>,
    ) -> Result<(), ViewModelError> {
        if let Some(ref recovery) = snapshot {
            recovery.validate().map_err(|_| ViewModelError::Invalid {
                field: "recovery_snapshot",
            })?;
        }
        self.recovery_snapshot = snapshot;
        Ok(())
    }

    /// Update `active_cwd` and queue a hot-CWD preview trigger when changed.
    pub fn set_active_cwd(&mut self, cwd: impl Into<String>) -> Result<bool, ViewModelError> {
        let next = cwd.into();
        validate_synergy_cwd(&next, "active_cwd")?;
        if self.active_cwd == next {
            return Ok(false);
        }
        self.active_cwd = next.clone();
        if !next.is_empty() {
            self.hot_cwd_preview = Some(next);
            Ok(true)
        } else {
            self.hot_cwd_preview = None;
            Ok(false)
        }
    }

    /// Consume any pending hot-CWD preview path emitted by [`Self::set_active_cwd`].
    pub fn take_hot_cwd_preview(&mut self) -> Option<String> {
        self.hot_cwd_preview.take()
    }

    /// Remote host summaries currently not in `ConnectionPhase::Connected`.
    pub fn disconnected_hosts(&self) -> Vec<&crate::synergy::RemoteHostSummary> {
        self.remote_hosts
            .iter()
            .filter(|host| !matches!(host.phase, crate::synergy::ConnectionPhase::Connected))
            .collect()
    }
}

fn validate_synergy_cwd(cwd: &str, field: &'static str) -> Result<(), ViewModelError> {
    if cwd.len() > MAX_SYNERGY_CWD_BYTES {
        return Err(ViewModelError::TooLarge {
            field,
            max: MAX_SYNERGY_CWD_BYTES,
        });
    }
    if cwd.chars().any(char::is_control) {
        return Err(ViewModelError::ControlCharacter { field });
    }
    Ok(())
}

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}
