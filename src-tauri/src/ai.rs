use crate::prompts::{self, PromptKey};
use serde::{Deserialize, Serialize};

const API_URL: &str = "https://api.anthropic.com/v1/messages";
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Abort a stream if no bytes arrive for this long. Without it, a
/// stalled-but-open connection (wifi drop mid-stream, hung proxy) left the
/// command pending forever — the ghost spinner never resolved.
const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);

// All system prompts live in `prompts.rs` so the user can review and
// override what malt sends. We pull them at call time via `prompts::get`.

// ─── Cooperative cancellation ───────────────────────────────────────
//
// The frontend hands each streaming command an optional `stream_id` and
// calls `cancel_ai_stream(id)` when the user dismisses the ghost /
// supersedes the request. The pumps poll `is_cancelled` between chunks
// and return early — dropping the response closes the connection, so the
// provider stops generating (and billing) within a token or two.

fn cancel_registry() -> &'static std::sync::Mutex<std::collections::HashSet<u64>> {
    static REG: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<u64>>> =
        std::sync::OnceLock::new();
    REG.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

pub fn cancel_stream(id: u64) {
    cancel_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id);
}

pub(crate) fn is_cancelled(id: Option<u64>) -> bool {
    match id {
        None => false,
        Some(id) => cancel_registry()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&id),
    }
}

/// Forget a stream id once its command finishes — the registry must not
/// grow for the lifetime of the process.
pub(crate) fn clear_cancel(id: Option<u64>) {
    if let Some(id) = id {
        cancel_registry()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
    }
}

// ─── Wire types ─────────────────────────────────────────────────────

#[derive(Serialize)]
struct MessagesRequest<'a> {
    model: &'a str,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<OutputConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<ThinkingConfig>,
    messages: Vec<Message<'a>>,
}

#[derive(Serialize)]
struct OutputConfig {
    effort: &'static str,
}

#[derive(Serialize)]
struct ThinkingConfig {
    #[serde(rename = "type")]
    kind: &'static str,
}

/// Runaway guards for the visible text, not length controls: length is
/// asked for in the prompt (Settings → AI → length). A cap low enough to
/// shape the reply just cuts it off mid-sentence.
const COMPLETION_CAP: u32 = 2048;
const REWRITE_CAP: u32 = 4096;

/// Room for hidden thinking on top of the visible text a call wants.
const THINKING_HEADROOM: u32 = 8192;

/// Whether this Claude model thinks before writing when the request says
/// nothing about it. True from generation 5 on, and several of those can't
/// turn it off. Thinking is spent from `max_tokens`, so a cap sized for the
/// visible text alone can end the reply before its first word. Ids with no
/// readable generation count as thinking: spare room costs nothing.
fn thinks_by_default(model: &str) -> bool {
    model
        .split('-')
        .find_map(|part| part.parse::<u32>().ok())
        .map_or(true, |generation| generation >= 5)
}

/// `max_tokens` for a call that wants `visible` tokens of output.
fn token_budget(model: &str, visible: u32) -> u32 {
    if thinks_by_default(model) {
        visible + THINKING_HEADROOM
    } else {
        visible
    }
}

/// What can be done about a Claude model's thinking.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Thinking {
    /// Doesn't think unless asked, and malt never asks.
    Never,
    /// Thinks by default; this `thinking.type` turns it off.
    Optional(&'static str),
    /// Always thinks; the API rejects any attempt to turn it off.
    Always,
}

impl Thinking {
    pub fn id(self) -> &'static str {
        match self {
            Thinking::Never => "never",
            Thinking::Optional(_) => "optional",
            Thinking::Always => "always",
        }
    }
}

/// Unknown models count as `Always`: leaving thinking alone always works,
/// while sending an off switch a model doesn't have is a 400.
pub fn thinking_of(model: &str) -> Thinking {
    if !thinks_by_default(model) {
        return Thinking::Never;
    }
    let mut parts = model.split('-').skip(1);
    let family = parts.next().unwrap_or_default();
    let major = parts.next().and_then(|p| p.parse::<u32>().ok());
    // A trailing snapshot date is not a minor version.
    let minor = parts
        .next()
        .and_then(|p| p.parse::<u32>().ok())
        .filter(|&m| m < 100)
        .unwrap_or(0);
    match (family, major, minor) {
        ("sonnet" | "opus", Some(5), 0) | ("haiku", Some(5), 5) => Thinking::Optional("disabled"),
        ("sonnet", Some(5), 5) => Thinking::Optional("between_tools"),
        _ => Thinking::Always,
    }
}

fn thinking_config(model: &str, skip: bool) -> Option<ThinkingConfig> {
    match thinking_of(model) {
        Thinking::Optional(kind) if skip => Some(ThinkingConfig { kind }),
        _ => None,
    }
}

/// The user's "skip thinking" choice (Settings → AI), where the model has one.
fn thinking_pref(model: &str) -> Option<ThinkingConfig> {
    thinking_config(model, crate::config::load().claude_no_think)
}

/// Low effort for short calls the user is waiting on. Older models
/// reject the field, so it is only sent to those that think by default.
fn quick(model: &str) -> Option<OutputConfig> {
    thinks_by_default(model).then_some(OutputConfig { effort: "low" })
}

#[derive(Deserialize)]
struct StreamEvent {
    #[serde(default)]
    delta: Option<StreamDelta>,
    #[serde(default)]
    error: Option<ApiErrorBody>,
}

#[derive(Deserialize)]
struct StreamDelta {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    stop_reason: Option<String>,
}

#[derive(Serialize)]
struct Message<'a> {
    role: &'a str,
    content: &'a str,
}

#[derive(Deserialize)]
struct MessagesResponse {
    content: Vec<ContentBlock>,
    #[serde(default)]
    stop_reason: Option<String>,
}

#[derive(Deserialize)]
struct ContentBlock {
    #[serde(default)]
    text: Option<String>,
}

#[derive(Deserialize)]
struct ApiError {
    error: ApiErrorBody,
}

#[derive(Deserialize)]
struct ApiErrorBody {
    message: String,
}

#[derive(Deserialize)]
struct TagsBlob {
    tags: Vec<String>,
}

#[derive(Deserialize)]
struct EntitiesBlob {
    entities: Vec<String>,
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// Client for STREAMING calls. `reqwest`'s `.timeout()` is a *total*
/// request deadline — applying it to a stream kills the whole request
/// at the deadline even while tokens are still flowing, truncating long
/// brews / completions mid-sentence. Streaming gets a connect timeout
/// (fail fast on a dead endpoint); per-chunk liveness is enforced by
/// IDLE_TIMEOUT in the pump instead.
fn streaming_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

async fn send(req: MessagesRequest<'_>, api_key: &str) -> Result<String, String> {
    let resp = client()
        .post(API_URL)
        .header("x-api-key", api_key)
        .header("anthropic-version", ANTHROPIC_VERSION)
        .header("content-type", "application/json")
        .json(&req)
        .send()
        .await
        .map_err(|e| format!("network error: {e}"))?;

    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| format!("read error: {e}"))?;

    if !status.is_success() {
        if let Ok(api_err) = serde_json::from_str::<ApiError>(&text) {
            return Err(format!("{} ({})", api_err.error.message, status));
        }
        return Err(format!("HTTP {}: {}", status, text));
    }

    let parsed: MessagesResponse =
        serde_json::from_str(&text).map_err(|e| format!("parse error: {e}"))?;
    let reply = parsed
        .content
        .into_iter()
        .filter_map(|b| b.text)
        .collect::<Vec<_>>()
        .join("");
    check_reply(!reply.trim().is_empty(), parsed.stop_reason.as_deref())?;
    Ok(reply)
}

/// A reply with no visible text is a failure the user would otherwise
/// never see (dots, then nothing). A refusal is one even after some text.
fn check_reply(has_text: bool, stop_reason: Option<&str>) -> Result<(), String> {
    match stop_reason {
        Some("refusal") => Err("the model declined this request".to_string()),
        _ if has_text => Ok(()),
        Some("max_tokens") => Err(
            "the model used its whole token budget thinking and wrote nothing \u{2014} try again, \
             or pick a faster model in Settings \u{2192} AI"
                .to_string(),
        ),
        _ => Err("the model finished without writing anything \u{2014} try again".to_string()),
    }
}

/// What one Anthropic stream has produced so far.
#[derive(Default)]
struct StreamOutcome {
    has_text: bool,
    stop_reason: Option<String>,
}

impl StreamOutcome {
    /// Take one SSE `data:` payload; returns visible text to emit, if any.
    fn take(&mut self, data: &str) -> Result<Option<String>, String> {
        let Ok(parsed) = serde_json::from_str::<StreamEvent>(data) else {
            return Ok(None);
        };
        // Mid-stream error event (overloaded_error etc.): surface it
        // instead of letting the stream end "successfully" short.
        if let Some(err) = parsed.error {
            return Err(err.message);
        }
        let Some(delta) = parsed.delta else {
            return Ok(None);
        };
        if delta.stop_reason.is_some() {
            self.stop_reason = delta.stop_reason;
        }
        if let Some(text) = &delta.text {
            self.has_text |= !text.trim().is_empty();
        }
        Ok(delta.text)
    }

    fn truncated(&self) -> bool {
        self.stop_reason.as_deref() == Some("max_tokens")
    }
}

use crate::openai_compat::SseAssembler;

/// Read an Anthropic streaming response to completion, invoking `on_text`
/// per delta. One pump for all four generation paths (completion, rewrite,
/// brew, raw) — they used to be four near-identical copies, each with the
/// same three latent bugs: per-chunk lossy UTF-8 decoding that turned a
/// multibyte token split across TCP chunks into U+FFFD; no idle timeout
/// (a stalled connection hung forever); and `error` SSE events silently
/// swallowed, so an overloaded upstream looked like a clean, short
/// completion.
async fn pump_anthropic_sse<F>(
    mut resp: reqwest::Response,
    stream_id: Option<u64>,
    mut on_text: F,
) -> Result<StreamOutcome, String>
where
    F: FnMut(&str),
{
    let mut asm = SseAssembler::new();
    let mut outcome = StreamOutcome::default();
    loop {
        if is_cancelled(stream_id) {
            // Dropping `resp` closes the connection — generation stops
            // upstream. The user moved on; this is a clean exit.
            return Ok(outcome);
        }
        let chunk = match tokio::time::timeout(IDLE_TIMEOUT, resp.chunk()).await {
            Ok(Ok(Some(c))) => c,
            Ok(Ok(None)) => break,
            Ok(Err(e)) => return Err(format!("chunk error: {e}")),
            Err(_) => {
                return Err(format!(
                    "stream stalled (no data for {}s)",
                    IDLE_TIMEOUT.as_secs()
                ))
            }
        };
        for event in asm.push(&chunk) {
            for line in event.lines() {
                let Some(data) = line
                    .strip_prefix("data: ")
                    .or_else(|| line.strip_prefix("data:"))
                else {
                    continue;
                };
                if let Some(text) = outcome.take(data)? {
                    on_text(&text);
                }
            }
        }
    }
    check_reply(outcome.has_text, outcome.stop_reason.as_deref())?;
    Ok(outcome)
}

/// POST a streaming Anthropic request and pump it. Shared error handling
/// for the non-2xx case.
async fn stream_anthropic<F>(
    api_key: &str,
    req: MessagesRequest<'_>,
    stream_id: Option<u64>,
    on_text: F,
) -> Result<StreamOutcome, String>
where
    F: FnMut(&str),
{
    let resp = streaming_client()
        .post(API_URL)
        .header("x-api-key", api_key)
        .header("anthropic-version", ANTHROPIC_VERSION)
        .header("content-type", "application/json")
        .json(&req)
        .send()
        .await
        .map_err(|e| format!("network error: {e}"))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if let Ok(api_err) = serde_json::from_str::<ApiError>(&body) {
            return Err(format!("{} ({})", api_err.error.message, status));
        }
        return Err(format!("HTTP {}: {}", status, body));
    }
    pump_anthropic_sse(resp, stream_id, on_text).await
}

// Anthropic Models API response shape (GET /v1/models).
#[derive(Deserialize)]
struct AnthropicModelsResponse {
    data: Vec<AnthropicModelEntry>,
}
#[derive(Deserialize)]
struct AnthropicModelEntry {
    id: String,
}

/// Fetch Anthropic's live model list so the Settings picker stays
/// current without shipping a malt update per model launch.
pub async fn list_anthropic_models(api_key: &str) -> Result<Vec<String>, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let resp = client
        .get("https://api.anthropic.com/v1/models?limit=100")
        .header("x-api-key", api_key)
        .header("anthropic-version", ANTHROPIC_VERSION)
        .send()
        .await
        .map_err(|e| format!("network error: {e}"))?;
    let status = resp.status();
    let body = resp.text().await.map_err(|e| format!("read error: {e}"))?;
    if !status.is_success() {
        return Err(format!("HTTP {}: {}", status, body));
    }
    let parsed: AnthropicModelsResponse =
        serde_json::from_str(&body).map_err(|e| format!("parse error: {e}"))?;
    Ok(parsed.data.into_iter().map(|m| m.id).collect())
}

pub async fn test_call(api_key: &str, model: &str) -> Result<String, String> {
    let req = MessagesRequest {
        model,
        max_tokens: token_budget(model, 32),
        output_config: quick(model),
        thinking: thinking_pref(model),
        system: None,
        stream: None,
        messages: vec![Message {
            role: "user",
            content: "Reply with the single word: malt",
        }],
    };
    send(req, api_key).await
}

/// Append an optional steering note to a user message as a
/// `<direction>...</direction>` block. No-op when empty. Shared by every
/// generation path so steering works identically across providers.
fn with_direction(user_msg: String, direction: &str) -> String {
    let d = direction.trim();
    if d.is_empty() {
        user_msg
    } else {
        format!("{user_msg}\n\n<direction>{d}</direction>")
    }
}

/// Pick the mode tag the completion system prompt expects. The model is
/// much more reliable when the mode is explicit in the wrapper than when
/// it has to infer "before is empty, must be a fresh start".
fn completion_mode(before: &str, after: &str) -> &'static str {
    if before.trim().is_empty() && !after.trim().is_empty() {
        "begin"
    } else if !before.trim().is_empty() && after.trim().is_empty() {
        "continue"
    } else {
        "bridge"
    }
}

// ─── Multi-provider dispatch ────────────────────────────────────────
//
// Anthropic keeps its dedicated /v1/messages client (above); OpenAI,
// DeepSeek, Grok, and Gemini go through the shared OpenAI-compat client
// in `openai_compat.rs`. The dispatchers build the identical mode-tagged
// wrapper for both paths.

use crate::openai_compat;
use crate::providers::Provider;

/// Resolve the compat-client base URL: the user's config override wins
/// over the provider's compile-time default. This is how LM Studio gets
/// pointed at a non-localhost (e.g. Tailscale) endpoint. A per-call
/// config read, like `prompts::get` above — both are tiny JSON files.
fn compat_base_url(provider: Provider) -> Result<String, String> {
    crate::config::load()
        .base_url_for(provider)
        .ok_or_else(|| "provider lacks base URL".to_string())
}

/// Append a user-selected "house style" note (a #prompt-tagged note,
/// picked in the steer popup) to a feature's system prompt. Injected at
/// the system level so it applies as a standing instruction across all
/// providers, and AFTER the feature prompt so the output contract
/// (insert-only text, no chat) stays primary. No-op when empty.
fn with_style(system_prompt: String, style: &str) -> String {
    let s = style.trim();
    if s.is_empty() {
        return system_prompt;
    }
    format!(
        "{system_prompt}\n\n<style_guide>\nThe user selected this standing \
         style/persona note. Apply it to the text you produce while still \
         obeying every output rule above.\n{s}\n</style_guide>"
    )
}

/// Whether "skip thinking" (Settings → AI) applies to this call. Drives
/// two mechanisms at once, since neither alone is reliable across
/// models/servers: `chat_template_kwargs.enable_thinking=false` on the
/// request (the proper switch, honored when LM Studio forwards template
/// kwargs) and Qwen's `/no_think` soft switch in the USER message —
/// Qwen documents it for user prompts, and system-prompt placement is
/// reported not to work.
fn no_think_enabled(provider: Provider) -> bool {
    provider == Provider::LmStudio && crate::config::load().lmstudio_no_think
}

/// The `/no_think` soft-switch text for user messages; empty when the
/// toggle is off or the provider is hosted. Models without the
/// convention (e.g. gpt-oss) see a few harmless extra characters.
fn no_think_suffix(provider: Provider) -> &'static str {
    if no_think_enabled(provider) {
        "\n\n/no_think"
    } else {
        ""
    }
}

pub async fn dispatch_stream_completion<F>(
    provider: Provider,
    api_key: &str,
    model: &str,
    before: &str,
    after: &str,
    direction: &str,
    style: &str,
    sentences: Option<u8>,
    stream_id: Option<u64>,
    on_text: F,
) -> Result<(), String>
where
    F: FnMut(&str),
{
    let mode = completion_mode(before, after);
    let user_msg = with_direction(
        format!("<{mode}>{before}{{INSERT HERE}}{after}</{mode}>"),
        direction,
    );
    let mut system_prompt = with_style(prompts::get(PromptKey::Completion), style);
    if let Some(n) = sentences {
        system_prompt.push_str(&prompts::completion_length(n));
    }
    if provider == Provider::Anthropic {
        let req = MessagesRequest {
            model,
            max_tokens: token_budget(model, COMPLETION_CAP),
            output_config: quick(model),
            thinking: thinking_pref(model),
            system: Some(&system_prompt),
            stream: Some(true),
            messages: vec![Message {
                role: "user",
                content: &user_msg,
            }],
        };
        return stream_anthropic(api_key, req, stream_id, on_text)
            .await
            .map(|_| ());
    }
    let base_url = compat_base_url(provider)?;
    let user_msg = format!("{user_msg}{}", no_think_suffix(provider));
    openai_compat::stream(
        &base_url,
        api_key,
        model,
        Some(&system_prompt),
        &user_msg,
        Some(provider.token_limit(COMPLETION_CAP)),
        provider.token_param(),
        no_think_enabled(provider),
        stream_id,
        on_text,
    )
    .await
}

pub async fn dispatch_stream_rewrite<F>(
    provider: Provider,
    api_key: &str,
    model: &str,
    before: &str,
    selected: &str,
    after: &str,
    direction: &str,
    style: &str,
    stream_id: Option<u64>,
    on_text: F,
) -> Result<(), String>
where
    F: FnMut(&str),
{
    let user_msg = with_direction(
        format!("{before}<rewrite>{selected}</rewrite>{after}"),
        direction,
    );
    let system_prompt = with_style(prompts::get(PromptKey::Rewrite), style);
    if provider == Provider::Anthropic {
        let req = MessagesRequest {
            model,
            max_tokens: token_budget(model, REWRITE_CAP),
            output_config: quick(model),
            thinking: thinking_pref(model),
            system: Some(&system_prompt),
            stream: Some(true),
            messages: vec![Message {
                role: "user",
                content: &user_msg,
            }],
        };
        return stream_anthropic(api_key, req, stream_id, on_text)
            .await
            .map(|_| ());
    }
    let base_url = compat_base_url(provider)?;
    let user_msg = format!("{user_msg}{}", no_think_suffix(provider));
    openai_compat::stream(
        &base_url,
        api_key,
        model,
        Some(&system_prompt),
        &user_msg,
        Some(provider.token_limit(REWRITE_CAP)),
        provider.token_param(),
        no_think_enabled(provider),
        stream_id,
        on_text,
    )
    .await
}

/// Apply one brew-checklist instruction to a whole note. The model
/// re-emits the entire revised note (the frontend diffs it against the
/// original for review), so the token cap is generous. No `with_style`:
/// a standing style guide mutating a full-note revision would produce
/// unrequested changes all over the diff.
pub async fn dispatch_stream_implement<F>(
    provider: Provider,
    api_key: &str,
    model: &str,
    body: &str,
    instruction: &str,
    stream_id: Option<u64>,
    on_text: F,
) -> Result<(), String>
where
    F: FnMut(&str),
{
    // Size the output budget to the note: the model re-emits the whole
    // note plus edits, so ~2x its rough token count (chars/3) is
    // generous. The floor keeps small notes from being starved; the
    // ceiling keeps a runaway generation (a local model that never
    // emits EOS) from grinding toward 16k tokens on a short note.
    let limit = ((body.len() / 3) * 2 + 1024).clamp(1024, 8192) as u32;
    let user_msg = format!("<note>\n{body}\n</note>\n\n<instruction>\n{instruction}\n</instruction>");
    let system_prompt = prompts::get(PromptKey::Implement);
    if provider == Provider::Anthropic {
        let req = MessagesRequest {
            model,
            max_tokens: token_budget(model, limit),
            output_config: None,
            thinking: thinking_pref(model),
            system: Some(&system_prompt),
            stream: Some(true),
            messages: vec![Message {
                role: "user",
                content: &user_msg,
            }],
        };
        let outcome = stream_anthropic(api_key, req, stream_id, on_text).await?;
        // Accepting a cut-off revision would delete the note's tail.
        if outcome.truncated() {
            return Err("the revision hit the token limit and is cut off \u{2014} \
                        try it on a shorter note"
                .to_string());
        }
        return Ok(());
    }
    let base_url = compat_base_url(provider)?;
    let user_msg = format!("{user_msg}{}", no_think_suffix(provider));
    openai_compat::stream(
        &base_url,
        api_key,
        model,
        Some(&system_prompt),
        &user_msg,
        Some(provider.token_limit(limit)),
        provider.token_param(),
        no_think_enabled(provider),
        stream_id,
        on_text,
    )
    .await
}

pub async fn dispatch_stream_brew<F>(
    provider: Provider,
    api_key: &str,
    model: &str,
    body: &str,
    stream_id: Option<u64>,
    on_text: F,
) -> Result<(), String>
where
    F: FnMut(&str),
{
    let system_prompt = prompts::get(PromptKey::Brew);
    if provider == Provider::Anthropic {
        let req = MessagesRequest {
            model,
            // Generous: the brew prompt asks for ~400 words, but a
            // customized prompt (Settings → Prompts) can run long, and
            // a hard cut mid-list is worse than an unused ceiling.
            max_tokens: token_budget(model, 8192),
            output_config: None,
            thinking: thinking_pref(model),
            system: Some(&system_prompt),
            stream: Some(true),
            messages: vec![Message {
                role: "user",
                content: body,
            }],
        };
        return stream_anthropic(api_key, req, stream_id, on_text)
            .await
            .map(|_| ());
    }
    let base_url = compat_base_url(provider)?;
    let body = format!("{body}{}", no_think_suffix(provider));
    openai_compat::stream(
        &base_url,
        api_key,
        model,
        Some(&system_prompt),
        &body,
        Some(provider.token_limit(8192)),
        provider.token_param(),
        no_think_enabled(provider),
        stream_id,
        on_text,
    )
    .await
}

/// Raw streaming: send `prompt` as the sole user message with NO system
/// prompt and NO scaffolding. Powers two-pane prompting, where the user's
/// own notes ARE the prompt. Generous max_tokens since the prompt is a
/// full instruction, not a short continuation.
pub async fn dispatch_stream_raw<F>(
    provider: Provider,
    api_key: &str,
    model: &str,
    prompt: &str,
    stream_id: Option<u64>,
    on_text: F,
) -> Result<(), String>
where
    F: FnMut(&str),
{
    if provider == Provider::Anthropic {
        let req = MessagesRequest {
            model,
            max_tokens: token_budget(model, 2048),
            output_config: None,
            thinking: thinking_pref(model),
            system: None,
            stream: Some(true),
            messages: vec![Message {
                role: "user",
                content: prompt,
            }],
        };
        return stream_anthropic(api_key, req, stream_id, on_text)
            .await
            .map(|_| ());
    }
    let base_url = compat_base_url(provider)?;
    let prompt = format!("{prompt}{}", no_think_suffix(provider));
    openai_compat::stream(
        &base_url,
        api_key,
        model,
        None, // no system prompt — the notes are the whole prompt
        &prompt,
        Some(provider.token_limit(2048)),
        provider.token_param(),
        no_think_enabled(provider),
        stream_id,
        on_text,
    )
    .await
}

/// Extract the first {...} JSON object from a model reply (some models add
/// prose or fences around the JSON despite instructions).
fn json_slice(reply: &str) -> Result<&str, String> {
    let start = reply.find('{').ok_or("no JSON in reply")?;
    let end = reply.rfind('}').ok_or("no JSON in reply")? + 1;
    Ok(&reply[start..end])
}

fn sanitize_tags(blob: TagsBlob) -> Vec<String> {
    blob.tags
        .into_iter()
        .map(|t| {
            t.trim()
                .to_lowercase()
                .chars()
                .filter(|c| c.is_alphanumeric() || *c == '-')
                .collect::<String>()
        })
        .filter(|t| !t.is_empty())
        .take(5)
        .collect()
}

fn sanitize_entities(blob: EntitiesBlob) -> Vec<String> {
    blob.entities
        .into_iter()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .take(10)
        .collect()
}

/// Propose tags via the given provider + model. `model` comes from the
/// caller's config (per-provider override) — these one-shot paths used to
/// hardcode each provider's default model, silently ignoring the model the
/// user picked in Settings.
pub async fn dispatch_propose_tags(
    provider: Provider,
    api_key: &str,
    model: &str,
    body: &str,
) -> Result<Vec<String>, String> {
    let system_prompt = prompts::get(PromptKey::Tag);
    let reply = if provider == Provider::Anthropic {
        let req = MessagesRequest {
            model,
            max_tokens: token_budget(model, 256),
            output_config: quick(model),
            thinking: thinking_pref(model),
            system: Some(&system_prompt),
            stream: None,
            messages: vec![Message {
                role: "user",
                content: body,
            }],
        };
        send(req, api_key).await?
    } else {
        let base_url = compat_base_url(provider)?;
        let body = format!("{body}{}", no_think_suffix(provider));
        openai_compat::send(
            &base_url,
            api_key,
            model,
            Some(&system_prompt),
            &body,
            Some(provider.token_limit(256)),
            provider.token_param(),
            no_think_enabled(provider),
        )
        .await?
    };
    let blob: TagsBlob = serde_json::from_str(json_slice(&reply)?)
        .map_err(|e| format!("tag parse error: {e}: {reply}"))?;
    Ok(sanitize_tags(blob))
}

pub async fn dispatch_propose_entities(
    provider: Provider,
    api_key: &str,
    model: &str,
    body: &str,
) -> Result<Vec<String>, String> {
    let system_prompt = prompts::get(PromptKey::Entities);
    let reply = if provider == Provider::Anthropic {
        let req = MessagesRequest {
            model,
            max_tokens: token_budget(model, 512),
            output_config: quick(model),
            thinking: thinking_pref(model),
            system: Some(&system_prompt),
            stream: None,
            messages: vec![Message {
                role: "user",
                content: body,
            }],
        };
        send(req, api_key).await?
    } else {
        let base_url = compat_base_url(provider)?;
        let body = format!("{body}{}", no_think_suffix(provider));
        openai_compat::send(
            &base_url,
            api_key,
            model,
            Some(&system_prompt),
            &body,
            Some(provider.token_limit(512)),
            provider.token_param(),
            no_think_enabled(provider),
        )
        .await?
    };
    let blob: EntitiesBlob = serde_json::from_str(json_slice(&reply)?)
        .map_err(|e| format!("entities parse error: {e}: {reply}"))?;
    Ok(sanitize_entities(blob))
}

/// Connectivity test for any provider — used by the "test" button in
/// Settings → AI. One-shot, returns "ok" payload trimmed.
pub async fn dispatch_test(
    provider: Provider,
    api_key: &str,
    model: &str,
) -> Result<String, String> {
    if provider == Provider::Anthropic {
        return test_call(api_key, model).await;
    }
    let base_url = compat_base_url(provider)?;
    let user_msg = format!(
        "Reply with the single word: malt{}",
        no_think_suffix(provider)
    );
    openai_compat::send(
        &base_url,
        api_key,
        model,
        None,
        &user_msg,
        Some(provider.token_limit(32)),
        provider.token_param(),
        no_think_enabled(provider),
    )
    .await
    .and_then(|reply| {
        // A 200 with empty content means the token cap ran out before any
        // visible text (reasoning models) or the server returned nothing —
        // either way "ok" would be a lie the user pays for later.
        if reply.trim().is_empty() {
            Err("connected, but the model returned empty content — \
                 if this is a reasoning model, it may need a larger token budget"
                .to_string())
        } else {
            Ok(reply)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thinking_models_get_headroom_and_low_effort() {
        for m in ["claude-sonnet-5-6", "claude-opus-5-5", "claude-fable-5", "claude-haiku-5-5", "claude-next"] {
            assert_eq!(token_budget(m, 400), 400 + THINKING_HEADROOM, "{m}");
            assert!(quick(m).is_some(), "{m}");
        }
        for m in ["claude-haiku-4-5", "claude-opus-4-8", "claude-sonnet-4-20250514", "claude-3-5-sonnet-latest"] {
            assert_eq!(token_budget(m, 400), 400, "{m}");
            assert!(quick(m).is_none(), "{m}");
        }
    }

    #[test]
    fn effort_is_sent_only_when_set() {
        let body = |model| {
            serde_json::to_value(MessagesRequest {
                model,
                max_tokens: 1,
                system: None,
                stream: None,
                output_config: quick(model),
                thinking: thinking_config(model, true),
                messages: vec![],
            })
            .unwrap()
        };
        assert_eq!(body("claude-sonnet-5-6")["output_config"]["effort"], "low");
        assert!(body("claude-haiku-4-5").get("output_config").is_none());
        assert_eq!(body("claude-sonnet-5")["thinking"]["type"], "disabled");
        assert!(body("claude-sonnet-5-6").get("thinking").is_none());
        assert!(thinking_config("claude-sonnet-5", false).is_none());
    }

    #[test]
    fn thinking_is_only_switched_off_where_the_api_allows_it() {
        for m in ["claude-sonnet-5", "claude-sonnet-5-20260601", "claude-opus-5", "claude-haiku-5-5"] {
            assert_eq!(thinking_of(m), Thinking::Optional("disabled"), "{m}");
        }
        assert_eq!(thinking_of("claude-sonnet-5-5"), Thinking::Optional("between_tools"));
        for m in ["claude-sonnet-5-6", "claude-opus-5-5", "claude-opus-5-6", "claude-fable-5", "claude-fable-5-2", "claude-next"] {
            assert_eq!(thinking_of(m), Thinking::Always, "{m}");
        }
        for m in ["claude-haiku-4-5", "claude-opus-4-8"] {
            assert_eq!(thinking_of(m), Thinking::Never, "{m}");
        }
    }

    fn run(events: &[&str]) -> (String, Result<(), String>) {
        let (mut o, mut out) = (StreamOutcome::default(), String::new());
        for e in events {
            match o.take(e) {
                Ok(t) => out.push_str(&t.unwrap_or_default()),
                Err(e) => return (out, Err(e)),
            }
        }
        (out, check_reply(o.has_text, o.stop_reason.as_deref()))
    }

    const THINK: &str = r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}"#;
    const TEXT: &str = r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"malt"}}"#;
    const END: &str = r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#;
    const MAXED: &str = r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"}}"#;
    const REFUSED: &str = r#"{"type":"message_delta","delta":{"stop_reason":"refusal"}}"#;

    #[test]
    fn a_stream_without_visible_text_is_an_error() {
        assert_eq!(run(&[THINK, TEXT, END]), ("malt".to_string(), Ok(())));
        // Some text, then the cap: still usable for a completion.
        assert!(run(&[TEXT, MAXED]).1.is_ok());
        assert!(run(&[THINK, MAXED]).1.unwrap_err().contains("token budget"));
        assert!(run(&[THINK, END]).1.is_err());
        assert!(run(&[REFUSED]).1.unwrap_err().contains("declined"));
        let err = r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
        assert_eq!(run(&[TEXT, err]).1, Err("Overloaded".to_string()));
    }
}
