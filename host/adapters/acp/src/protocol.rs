//! ACP v1 wire types.
//!
//! Agent Client Protocol is JSON-RPC 2.0 with newline-delimited framing over a
//! child process' stdio. This module is the strictly typed projection of the
//! subset the Hub drives: the handshake, session lifecycle, prompt turn,
//! streaming `session/update` notifications and the agent-initiated
//! `session/request_permission` reverse request.
//!
//! Every type tolerates unknown fields and unknown enum values so a newer agent
//! release cannot break the stream. Compatibility is one-directional: the
//! adapter ignores what it does not understand and never fabricates meaning for
//! it.

use serde::Deserialize;
use serde_json::Value;

/// Product key registered with the Hub.
pub const PRODUCT_KEY: &str = "acp";

/// ACP protocol version this adapter speaks and requires.
pub const PROTOCOL_VERSION: u32 = 1;

/// Client name reported in `initialize.clientInfo.name`.
pub const CLIENT_NAME: &str = "whalerein-hub";

/// Config option id Antigravity (and ACP agents generally) use for the
/// reasoning/thought level.
pub const THOUGHT_LEVEL_CONFIG_ID: &str = "thought_level";

/// ACP method and notification names.
pub mod method {
    pub const INITIALIZE: &str = "initialize";
    pub const AUTHENTICATE: &str = "authenticate";
    pub const SESSION_NEW: &str = "session/new";
    pub const SESSION_LOAD: &str = "session/load";
    pub const SESSION_LIST: &str = "session/list";
    pub const SESSION_PROMPT: &str = "session/prompt";
    pub const SESSION_CANCEL: &str = "session/cancel";
    pub const SESSION_SET_MODEL: &str = "session/set_model";
    pub const SESSION_SET_CONFIG_OPTION: &str = "session/set_config_option";
    pub const SESSION_REQUEST_PERMISSION: &str = "session/request_permission";
    pub const SESSION_UPDATE: &str = "session/update";
}

/// JSON-RPC error code returned for an unknown method. The adapter uses it to
/// fall back to its local inventory when an agent does not implement a verb.
pub const METHOD_NOT_FOUND: i64 = -32601;

/// JSON-RPC error code families ACP agents use for a missing login.
const AUTH_ERROR_CODES: &[i64] = &[-32000, -32001];

/// `initialize` result.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct InitializeResult {
    pub protocol_version: Option<u32>,
    pub agent_info: Option<AgentInfo>,
    pub agent_capabilities: AgentCapabilities,
    #[serde(deserialize_with = "deserialize_vec_or_default")]
    pub auth_methods: Vec<AuthMethod>,
}

impl InitializeResult {
    /// The version the agent proved, when it reported one.
    pub fn version(&self) -> Option<u32> {
        self.protocol_version
    }

    /// Display name and version of the connected agent for the instance label.
    pub fn agent_label(&self) -> Option<String> {
        let info = self.agent_info.as_ref()?;
        let name = info.name.trim();
        if name.is_empty() {
            return None;
        }
        Some(match info.version.as_deref().map(str::trim) {
            Some(version) if !version.is_empty() => format!("{name} {version}"),
            _ => name.to_string(),
        })
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AgentInfo {
    pub name: String,
    pub title: Option<String>,
    pub version: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AgentCapabilities {
    /// Whether the agent can replay a persisted session through `session/load`.
    #[serde(deserialize_with = "deserialize_flag")]
    pub load_session: bool,
    #[serde(deserialize_with = "deserialize_prompt_capabilities")]
    pub prompt_capabilities: PromptCapabilities,
    #[serde(deserialize_with = "deserialize_session_capabilities")]
    pub session_capabilities: SessionCapabilities,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PromptCapabilities {
    #[serde(deserialize_with = "deserialize_flag")]
    pub image: bool,
    #[serde(deserialize_with = "deserialize_flag")]
    pub audio: bool,
    #[serde(deserialize_with = "deserialize_flag")]
    pub embedded_context: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SessionCapabilities {
    /// Whether the agent can enumerate sessions through `session/list`.
    #[serde(deserialize_with = "deserialize_flag")]
    pub list: bool,
}

/// One advertised login mechanism. Its id is only ever used to build the
/// owner-facing hint, never stored or forwarded.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AuthMethod {
    pub id: String,
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// `session/new` result.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct NewSessionResult {
    pub session_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_vec_or_default")]
    pub models: Vec<Value>,
    #[serde(default, deserialize_with = "deserialize_vec_or_default")]
    pub config_options: Vec<ConfigOption>,
    pub modes: Option<SessionModes>,
}

/// `session/load` result (ACP allows an empty acknowledgement).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LoadSessionResult {
    #[serde(default, deserialize_with = "deserialize_vec_or_default")]
    pub models: Vec<Value>,
    #[serde(default, deserialize_with = "deserialize_vec_or_default")]
    pub config_options: Vec<ConfigOption>,
}

/// `session/list` result.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SessionListResult {
    #[serde(default, deserialize_with = "deserialize_vec_or_default")]
    pub sessions: Vec<SessionInfo>,
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SessionInfo {
    #[serde(default, deserialize_with = "deserialize_string_option")]
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    pub title: Option<String>,
    /// ISO 8601 text in canonical ACP v1; a Unix millisecond number is also
    /// accepted for agents that predate the schema.
    #[serde(default, deserialize_with = "deserialize_timestamp_option")]
    pub updated_at: Option<i64>,
}

/// `session/prompt` request prompt entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptBlock {
    pub text: String,
}

impl PromptBlock {
    pub fn text(text: impl Into<String>) -> Self {
        Self { text: text.into() }
    }

    pub fn to_wire(&self) -> Value {
        serde_json::json!({ "type": "text", "text": self.text })
    }
}

/// One model the agent exposes.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AgentModel {
    #[serde(default, deserialize_with = "deserialize_string_option")]
    pub model_id: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
}

/// One per-session configuration option.
///
/// ACP v1 has no `session/set_model`: model selection, thought level and every
/// other selector is a session configuration option, identified by `id` and
/// optionally categorised by `category` (`model`, `model_config`,
/// `thought_level`, `mode`, `speed`). The adapter therefore resolves the model
/// and effort selectors from this list instead of assuming fixed ids.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ConfigOption {
    #[serde(default, deserialize_with = "deserialize_string_option")]
    pub id: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
    /// Semantic selector kind. Advisory only: an unknown or missing category
    /// must still be handled.
    #[serde(default, deserialize_with = "deserialize_string_option")]
    pub category: Option<String>,
    /// `select` or `boolean`.
    #[serde(
        rename = "type",
        default,
        deserialize_with = "deserialize_string_option"
    )]
    pub option_type: Option<String>,
    #[serde(default, deserialize_with = "deserialize_string_option")]
    pub current_value: Option<String>,
    #[serde(default, deserialize_with = "deserialize_vec_or_default")]
    pub options: Vec<ConfigOptionValue>,
}

impl ConfigOption {
    pub fn id(&self) -> Option<&str> {
        self.id.as_deref().filter(|id| !id.is_empty())
    }

    pub fn category(&self) -> &str {
        self.category.as_deref().unwrap_or_default()
    }

    fn matches(&self, category: &str, ids: &[&str]) -> bool {
        self.category() == category || self.id().is_some_and(|id| ids.contains(&id))
    }
}

/// The session configuration option that selects the model, when the agent
/// exposes one.
pub fn model_config_option(options: &[ConfigOption]) -> Option<&ConfigOption> {
    options
        .iter()
        .find(|option| option.matches("model", &["model", "model_id", "modelId"]))
}

/// The session configuration option that selects the thought/reasoning level.
pub fn thought_level_config_option(options: &[ConfigOption]) -> Option<&ConfigOption> {
    options
        .iter()
        .find(|option| option.matches("thought_level", &[THOUGHT_LEVEL_CONFIG_ID]))
}

/// Parse an ACP session timestamp: ISO 8601 text (the v1 `session/list` shape)
/// or a Unix millisecond number, into Unix milliseconds.
pub fn parse_timestamp(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => parse_iso8601(text),
        _ => None,
    }
}

/// Minimal RFC 3339 parser: `YYYY-MM-DDTHH:MM:SS[.fff][Z|±HH:MM]`.
///
/// ACP only needs a comparable ordering key for session activity, so this
/// converts to Unix milliseconds without pulling in a date-time dependency.
pub fn parse_iso8601(text: &str) -> Option<i64> {
    let text = text.trim();
    let bytes = text.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let number = |start: usize, len: usize| -> Option<i64> {
        let slice = text.get(start..start + len)?;
        if !slice.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        slice.parse::<i64>().ok()
    };
    let year = number(0, 4)?;
    let month = number(5, 2)?;
    let day = number(8, 2)?;
    let hour = number(11, 2)?;
    let minute = number(14, 2)?;
    let second = number(17, 2)?;
    if !matches!(bytes[4], b'-') || !matches!(bytes[7], b'-') {
        return None;
    }
    if !matches!(bytes[10], b'T' | b't' | b' ')
        || !matches!(bytes[13], b':')
        || !matches!(bytes[16], b':')
    {
        return None;
    }
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let mut index = 19;
    let mut millis = 0i64;
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        let start = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        let fraction = text.get(start..index)?;
        if fraction.is_empty() {
            return None;
        }
        let mut digits = fraction.to_string();
        while digits.len() < 3 {
            digits.push('0');
        }
        millis = digits.get(..3)?.parse().ok()?;
    }
    // Offset: absent or `Z` means UTC.
    let offset_seconds = match bytes.get(index).copied() {
        None | Some(b'Z') | Some(b'z') => 0,
        Some(sign @ (b'+' | b'-')) => {
            let hours = number(index + 1, 2)?;
            let minutes = number(index + 4, 2)?;
            if hours > 23 || minutes > 59 {
                return None;
            }
            let magnitude = hours * 3600 + minutes * 60;
            if sign == b'-' {
                -magnitude
            } else {
                magnitude
            }
        }
        Some(_) => return None,
    };
    let days = days_from_civil(year, month, day)?;
    let seconds = days
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second)?;
    Some((seconds - offset_seconds) * 1000 + millis)
}

/// Days since the Unix epoch for one civil date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || year < 1 {
        return None;
    }
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_index = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    Some(era * 146_097 + day_of_era - 719_468)
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ConfigOptionValue {
    #[serde(default, deserialize_with = "deserialize_string_option")]
    pub value: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
    /// Nested choices when the agent sends a `SessionConfigSelectGroup`
    /// (`{ group, name, options: [...] }`).
    #[serde(default, deserialize_with = "deserialize_vec_or_default")]
    pub options: Vec<ConfigOptionValue>,
}

impl ConfigOption {
    /// Flatten flat and grouped (`SessionConfigSelectGroup`) option lists into
    /// selectable leaf values, never emitting group headers as option ids.
    pub fn flatten_options(&self) -> Vec<&ConfigOptionValue> {
        fn collect<'a>(items: &'a [ConfigOptionValue], out: &mut Vec<&'a ConfigOptionValue>) {
            for item in items {
                if !item.options.is_empty() {
                    collect(&item.options, out);
                } else {
                    out.push(item);
                }
            }
        }
        let mut flat = Vec::new();
        collect(&self.options, &mut flat);
        flat
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SessionModes {
    #[serde(default, deserialize_with = "deserialize_string_option")]
    pub current_mode_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_vec_or_default")]
    pub available_modes: Vec<Value>,
}

/// `session/prompt` result.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PromptResult {
    pub stop_reason: Option<String>,
}

impl PromptResult {
    pub fn stop_reason(&self) -> StopReason {
        StopReason::parse(self.stop_reason.as_deref())
    }
}

/// Every `stopReason` ACP defines plus a forward-compatible default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    MaxTurnRequests,
    Refusal,
    Cancelled,
    Unknown,
}

impl StopReason {
    pub fn parse(value: Option<&str>) -> Self {
        match value.map(str::trim) {
            Some("end_turn") => Self::EndTurn,
            Some("max_tokens") => Self::MaxTokens,
            Some("max_turn_requests") => Self::MaxTurnRequests,
            Some("refusal") => Self::Refusal,
            Some("cancelled") => Self::Cancelled,
            // An unrecognized reason is still a completed turn: the agent
            // answered the prompt request, so the attempt is no longer live.
            _ => Self::Unknown,
        }
    }

    /// Whether the agent's answer is the committed result of the turn.
    ///
    /// `cancelled` is the only reason that proves the turn produced no
    /// committed answer. Every other reason means the agent stopped on its own
    /// terms and its output is the durable answer.
    pub fn committed(self) -> bool {
        !matches!(self, Self::Cancelled)
    }

    /// Owner-facing explanation for a stop reason that truncated the answer.
    pub fn notice_summary(self) -> Option<&'static str> {
        match self {
            Self::MaxTokens => Some("The agent stopped at its output token limit."),
            Self::MaxTurnRequests => {
                Some("The agent stopped after reaching its turn request limit.")
            }
            Self::Refusal => Some("The agent declined to continue this turn."),
            _ => None,
        }
    }

    pub fn wire_name(self) -> &'static str {
        match self {
            Self::EndTurn => "end_turn",
            Self::MaxTokens => "max_tokens",
            Self::MaxTurnRequests => "max_turn_requests",
            Self::Refusal => "refusal",
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
        }
    }
}

/// One `session/update` payload.
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "sessionUpdate", rename_all = "snake_case")]
pub enum SessionUpdate {
    UserMessageChunk {
        #[serde(default)]
        content: ContentBlock,
    },
    AgentMessageChunk {
        #[serde(default)]
        content: ContentBlock,
    },
    AgentThoughtChunk {
        #[serde(default)]
        content: ContentBlock,
    },
    #[serde(rename_all = "camelCase")]
    ToolCall {
        #[serde(default, deserialize_with = "deserialize_string_option")]
        tool_call_id: Option<String>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        kind: Option<String>,
        #[serde(default)]
        status: Option<String>,
        #[serde(default, deserialize_with = "deserialize_vec_or_default")]
        content: Vec<ToolCallContent>,
        #[serde(default)]
        raw_input: Option<Value>,
        #[serde(default, deserialize_with = "deserialize_vec_or_default")]
        locations: Vec<Value>,
    },
    #[serde(rename_all = "camelCase")]
    ToolCallUpdate {
        #[serde(default, deserialize_with = "deserialize_string_option")]
        tool_call_id: Option<String>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        kind: Option<String>,
        #[serde(default)]
        status: Option<String>,
        #[serde(default, deserialize_with = "deserialize_vec_or_default")]
        content: Vec<ToolCallContent>,
        #[serde(default)]
        raw_input: Option<Value>,
    },
    #[serde(rename_all = "camelCase")]
    SessionInfoUpdate {
        #[serde(default)]
        title: Option<String>,
        #[serde(default, deserialize_with = "deserialize_timestamp_option")]
        updated_at: Option<i64>,
    },
    #[serde(rename_all = "camelCase")]
    CurrentModeUpdate {
        #[serde(default, deserialize_with = "deserialize_string_option")]
        mode_id: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    ConfigOptionUpdate {
        #[serde(default, deserialize_with = "deserialize_string_option")]
        config_id: Option<String>,
        #[serde(default, deserialize_with = "deserialize_string_option")]
        value: Option<String>,
        #[serde(default, deserialize_with = "deserialize_vec_or_default")]
        config_options: Vec<ConfigOption>,
    },
    #[serde(other)]
    Unknown,
}

/// One content block. Only text is projected; other media is acknowledged and
/// dropped so an image or resource block cannot break the stream.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ContentBlock {
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub text: Option<String>,
}

impl ContentBlock {
    /// Text this block contributes, when it is a text block.
    pub fn text(&self) -> Option<&str> {
        self.text.as_deref().filter(|text| !text.is_empty())
    }
}

/// One piece of a tool call's content union.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ToolCallContent {
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub content: Option<ContentBlock>,
    pub path: Option<String>,
    pub old_text: Option<String>,
    pub new_text: Option<String>,
}

impl ToolCallContent {
    /// A bounded human-readable summary of this content part.
    pub fn summary(&self) -> Option<String> {
        if let Some(text) = self.content.as_ref().and_then(ContentBlock::text) {
            return Some(text.to_string());
        }
        self.path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(str::to_string)
    }
}

/// `session/request_permission` parameters.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RequestPermissionParams {
    #[serde(default, deserialize_with = "deserialize_string_option")]
    pub session_id: Option<String>,
    pub tool_call: Option<PermissionToolCall>,
    #[serde(default, deserialize_with = "deserialize_vec_or_default")]
    pub options: Vec<PermissionOption>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PermissionToolCall {
    #[serde(default, deserialize_with = "deserialize_string_option")]
    pub tool_call_id: Option<String>,
    pub title: Option<String>,
    pub kind: Option<String>,
    pub status: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PermissionOption {
    #[serde(default, deserialize_with = "deserialize_string_option")]
    pub option_id: Option<String>,
    pub name: Option<String>,
    pub kind: Option<String>,
}

impl PermissionOption {
    pub fn option_id(&self) -> Option<&str> {
        self.option_id.as_deref().filter(|id| !id.is_empty())
    }

    pub fn kind_name(&self) -> &str {
        self.kind.as_deref().unwrap_or_default()
    }
}

/// The `session/request_permission` result the Hub replies with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionOutcome {
    Selected { option_id: String },
    Cancelled,
}

impl PermissionOutcome {
    pub fn to_wire(&self) -> Value {
        match self {
            Self::Selected { option_id } => serde_json::json!({
                "outcome": { "outcome": "selected", "optionId": option_id }
            }),
            Self::Cancelled => serde_json::json!({ "outcome": { "outcome": "cancelled" } }),
        }
    }
}

/// `session/update` notification parameters.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionUpdateNotification {
    #[serde(default, deserialize_with = "deserialize_string_option")]
    pub session_id: Option<String>,
    pub update: SessionUpdate,
}

/// Whether a JSON-RPC error proves the agent is not signed in.
///
/// ACP agents answer an unauthenticated call with a `-32000`-family code or with
/// text that names the login requirement. Mapping it to a definite answer keeps
/// the Hub from retrying a call that can only succeed after the owner signs in.
pub fn is_authentication_error(code: i64, message: &str, data: Option<&Value>) -> bool {
    if AUTH_ERROR_CODES.contains(&code) {
        return true;
    }
    let mut haystack = message.to_ascii_lowercase();
    if let Some(data) = data {
        if let Some(text) = data.as_str() {
            haystack.push(' ');
            haystack.push_str(&text.to_ascii_lowercase());
        }
    }
    [
        "auth",
        "login",
        "log in",
        "sign in",
        "signin",
        "credential",
        "unauthorized",
    ]
    .iter()
    .any(|needle| haystack.contains(needle))
}

/// Build the `initialize` parameters.
pub fn initialize_params() -> Value {
    serde_json::json!({
        "protocolVersion": PROTOCOL_VERSION,
        "clientInfo": {
            "name": CLIENT_NAME,
            "title": "WhaleRein Hub",
            "version": env!("CARGO_PKG_VERSION"),
        },
        // The agent keeps ownership of its own filesystem and terminal. The Hub
        // answers no client filesystem or terminal methods, so it must not
        // advertise them.
        "clientCapabilities": {
            "fs": { "readTextFile": false, "writeTextFile": false },
            "terminal": false,
        },
    })
}

/// Build `session/new` parameters.
pub fn new_session_params(cwd: &str) -> Value {
    serde_json::json!({ "cwd": cwd, "mcpServers": [] })
}

/// Build `session/load` parameters.
pub fn load_session_params(session_id: &str, cwd: &str) -> Value {
    serde_json::json!({ "sessionId": session_id, "cwd": cwd, "mcpServers": [] })
}

/// Build `session/prompt` parameters.
pub fn prompt_params(session_id: &str, blocks: &[PromptBlock]) -> Value {
    serde_json::json!({
        "sessionId": session_id,
        "prompt": blocks.iter().map(PromptBlock::to_wire).collect::<Vec<_>>(),
    })
}

/// Build the `session/cancel` notification parameters.
pub fn cancel_params(session_id: &str) -> Value {
    serde_json::json!({ "sessionId": session_id })
}

/// Build `session/set_model` parameters.
pub fn set_model_params(session_id: &str, model_id: &str) -> Value {
    serde_json::json!({ "sessionId": session_id, "modelId": model_id })
}

/// Build `session/set_config_option` parameters.
pub fn set_config_option_params(session_id: &str, config_id: &str, value: &str) -> Value {
    serde_json::json!({ "sessionId": session_id, "configId": config_id, "value": value })
}

/// The `cancelled` outcome used to settle a permission this Hub abandons.
pub fn cancelled_permission_result() -> Value {
    PermissionOutcome::Cancelled.to_wire()
}

/// Deserialize a JSON object into `T`, defaulting on a missing or non-object
/// payload so a sparse agent answer never fails a whole session.
pub fn decode_object<T: serde::de::DeserializeOwned + Default>(value: Value) -> T {
    match value {
        Value::Null => T::default(),
        Value::Object(map) => serde_json::from_value(Value::Object(map)).unwrap_or_default(),
        _ => T::default(),
    }
}

// ---------------------------------------------------------------------------
// Tolerant field decoders. ACP implementations disagree about whether a
// capability is a boolean, a presence marker or an object, so the adapter
// accepts every truthful shape and treats only an explicit absence as "no".
// ---------------------------------------------------------------------------

/// Accept `true`/`false`, a presence marker object, or a nested capability
/// object as "supported".
pub fn deserialize_flag<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(match value {
        Value::Bool(flag) => flag,
        Value::Object(_) => true,
        Value::String(text) => !text.is_empty(),
        _ => false,
    })
}

pub fn deserialize_vec_or_default<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = Value::deserialize(deserializer)?;
    Ok(match value {
        Value::Array(items) => items
            .into_iter()
            .filter_map(|item| serde_json::from_value(item).ok())
            .collect(),
        _ => Vec::new(),
    })
}

/// Accept a capability object or a boolean presence/absence marker.
pub fn deserialize_session_capabilities<'de, D>(
    deserializer: D,
) -> Result<SessionCapabilities, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(match value {
        Value::Bool(flag) => SessionCapabilities { list: flag },
        Value::String(text) => SessionCapabilities {
            list: !text.is_empty(),
        },
        Value::Object(_) => serde_json::from_value(value).unwrap_or_default(),
        _ => SessionCapabilities::default(),
    })
}

/// Accept a capability object or a boolean presence/absence marker.
pub fn deserialize_prompt_capabilities<'de, D>(
    deserializer: D,
) -> Result<PromptCapabilities, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(match value {
        Value::Bool(flag) => PromptCapabilities {
            image: flag,
            audio: flag,
            embedded_context: flag,
        },
        Value::String(text) => {
            let flag = !text.is_empty();
            PromptCapabilities {
                image: flag,
                audio: flag,
                embedded_context: flag,
            }
        }
        Value::Object(_) => serde_json::from_value(value).unwrap_or_default(),
        _ => PromptCapabilities::default(),
    })
}

pub fn deserialize_string_option<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(match value {
        Value::String(text) => Some(text),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    })
}

/// Accept an ISO 8601 string or a Unix millisecond number as Unix milliseconds.
pub fn deserialize_timestamp_option<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(parse_timestamp(&value))
}

pub fn deserialize_i64_option<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(match value {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    })
}
