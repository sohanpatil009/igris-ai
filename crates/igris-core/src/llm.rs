//! Local LLM inference through llama.cpp (no Ollama).
//!
//! One of the GGUFs in `assets/llama-cpp/models/` is served by the bundled
//! `llama-server` (Vulkan GPU build in `assets/llama-cpp/vulkan/`), which
//! exposes an HTTP API on localhost. `MOON_LLM_MODEL` picks the model:
//! `lfm3` (default), `qwen` (Qwen3.5-4B) or `qwen-moe` (Qwen3.5-2B-MoE).
//! This module either reuses an already-running server or starts one as a
//! detached child process; the process intentionally keeps running after
//! this app exits so later runs skip the model load cost.
//!
//! Prompts are rendered here (in each model's own ChatML dialect) and sent
//! to the raw `/v1/completions` endpoint instead of the chat endpoint.
//! llama-server reuses the longest common token prefix of a slot's KV cache;
//! with a hand-rendered prompt every prefill ping (partial transcript while
//! the user is still speaking) is a strict token-prefix of the final
//! request, so the final request only processes the few tokens spoken since
//! the last ping. The chat endpoint re-tokenizes per request and defeats
//! that reuse.

use crate::paths;
use crate::toolparse;
use crate::tools;
use serde_json::{Value, json};
use std::io::{BufRead, Read, Write};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/* Two llama.cpp builds ship in the assets tree: a Vulkan (GPU) build in
 * assets/llama-cpp/vulkan and a pure-CPU build in assets/llama-cpp/cpu
 * (both recent
 * enough for every flag below). ensure_server() tries the GPU build
 * first and falls back to the CPU build whenever it cannot run on this
 * machine - no Vulkan driver, too little VRAM, early crash, startup
 * timeout - so the same app runs on gaming rigs and office laptops
 * alike. `--cpu` (or MOON_LLM_CPU=1) skips the GPU attempt. NOTE: if the
 * flags below change, kill any leftover llama-server so the next run
 * starts one with the new configuration. */
/* Fragments under the resolved asset root (crate::paths) â€” resolved at
 * use time so every front-end finds them regardless of its CWD. */
const LLAMA_GPU_EXE: &str = "llama-cpp/vulkan/llama-server.exe";
const LLAMA_CPU_EXE: &str = "llama-cpp/cpu/llama-server.exe";
const PORT: u16 = 8081;
const CTX_TOKENS: i64 = 32768;
/// Liquid's recommended sampling defaults for general use.
const TEMPERATURE: f64 = 0.1;
const TOP_K: i64 = 50;
/// Default persona for terminal `chat`: general-purpose assistant that
/// answers quickly and directly.
const SYSTEM_PROMPT: &str = "You are a general purpose assistant. Reply in a professional, natural tone with a short, clear and accurate answer. No filler, no preamble, get straight to the point. ACTIONS: when the user asks you to play, open, launch, close, set, start or click something, do it with the tools and then reply with ONE short confirmation, e.g. 'Playing the song.' or 'Notepad is open.' Never list the steps you took or explain the tool call. Do not output raw URLs, links, tool names or protocol text unless the user explicitly asks for them; say the name of the song, page or file instead. Informational questions that need explanation get a clear, detailed answer.";

/* ================================================================ */
/* Model profiles: one runtime, several GGUFs                        */
/* ================================================================ */

/* The tool protocol and stream filters are model-agnostic, but the
 * prompt skeleton is not: LFM3 and Qwen3.5 both speak ChatML, yet they
 * disagree on the BOS token and on the "thinking disabled" assistant
 * prefix. A profile keeps those differences (and the server flags that
 * go with them) in one place; every other layer stays shared. */
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PromptStyle {
    Lfm3,
    Qwen35,
}

#[derive(Clone, Copy, Debug)]
struct ModelProfile {
    key: &'static str,
    gguf: &'static str,
    label: &'static str,
    style: PromptStyle,
    /// LFM3 mixes sliding-window attention layers; its KV-shift reuse
    /// needs --swa-full. Qwen3.5 has no SWA layers, so leave it off.
    swa_full: bool,
}

const PROFILES: &[ModelProfile] = &[
    ModelProfile {
        key: "lfm3",
        gguf: "llama-cpp/models/LFM3-Omni-2B-Q4_K_M.gguf",
        label: "LFM3-Omni-2B",
        style: PromptStyle::Lfm3,
        swa_full: true,
    },
    ModelProfile {
        key: "qwen",
        gguf: "llama-cpp/models/qwen3-5-4B-Q4_K_M.gguf",
        label: "Qwen3.5-4B",
        style: PromptStyle::Qwen35,
        swa_full: false,
    },
];

const DEFAULT_MODEL_KEY: &str = "lfm3";

/// Resolve a profile key. Unknown keys are a hard error here so the
/// caller can report the allowed list; the runtime itself falls back to
/// the default with a warning (a typo must not brick the assistant).
fn profile_for_key(key: &str) -> Option<&'static ModelProfile> {
    let key = key.trim().to_ascii_lowercase();
    /* A couple of obvious spellings are accepted as aliases so users
     * don't have to guess the exact key. */
    let key = match key.as_str() {
        "qwen3-5" | "qwen35" => "qwen",
        "qwen35moe" | "qwen3-5-moe" => "qwen-moe",
        other => other,
    };
    PROFILES.iter().find(|p| p.key == key)
}

/// The active profile, chosen by `MOON_LLM_MODEL` once per process.
/// `MOON_LLM_MODEL` accepts `lfm3`, `qwen` or `qwen-moe`; unset/invalid
/// selects `lfm3` (the model the bundled prompt protocol was tuned on).
fn profile() -> &'static ModelProfile {
    static ACTIVE: OnceLock<&'static ModelProfile> = OnceLock::new();
    *ACTIVE.get_or_init(|| match std::env::var("MOON_LLM_MODEL") {
        Ok(k) => profile_for_key(&k).unwrap_or_else(|| {
            eprintln!(
                "  llm       : unknown MOON_LLM_MODEL='{}' (choose: {}); using {DEFAULT_MODEL_KEY}",
                k,
                PROFILES
                    .iter()
                    .map(|p| p.key)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            profile_for_key(DEFAULT_MODEL_KEY).unwrap()
        }),
        Err(_) => profile_for_key(DEFAULT_MODEL_KEY).unwrap(),
    })
}

/// Persona for the voice assistant: replies are read aloud, so they must
/// be short, conversational and free of markdown/lists/emoji. The system
/// message is also a constant token prefix, so it caches after the first
/// exchange.
pub const VOICE_SYSTEM_PROMPT: &str = "You are a professional voice assistant. Speak naturally, like a capable person helping in real time: calm, direct and warm, without filler or theatrics. Keep spoken replies short, usually one or two sentences. For a completed action, give one brief confirmation such as 'Notepad is open.' or 'Done. The report is saved.' If a question genuinely needs explanation, give a clear answer in plain spoken sentences, longest only as needed, and offer more detail instead of reading everything. Never use markdown, bullet lists, headings, emoji, code, JSON, tool names or protocol text. Never read URLs, file paths, IDs, hashes or long technical strings aloud: say the page, song or file name instead, and give a full path or link only when the user explicitly asks. Do not narrate steps, apologise repeatedly or claim an action is done before its tool result confirms it. If something failed, say what failed in one plain sentence and the next best option. Ask one short question only when a required detail is missing.";

/* ================================================================ */
/* ChatML rendering (LFM3)                                          */
/* ================================================================ */

/* LFM3's template is ChatML-style; llama-server renders prompts exactly
 * like this (verified against --log-prompts-dir dumps). Rendering here and
 * calling /v1/completions is what makes KV-prefix reuse work: a prefill
 * ping is a strict token-prefix of the final request, while the chat
 * endpoint re-tokenizes per request and defeats the reuse on this model.
 *
 * Assistant history turns must carry the generation prompt too (an empty
 * think block, thinking disabled), so the rendered text matches the tokens
 * the server cached while generating that reply. */

const IM_START: &str = "<|im_start|>";
const IM_END: &str = "<|im_end|>";
/* Per-style prompt fragments, transcribed from each GGUF's own
 * `tokenizer.chat_template` (verified 2026-11-22 with a metadata reader).
 * Both families are ChatML, but LFM3 emits a BOS token and closes the
 * empty think inline (`<think></think>`); Qwen3.5 emits no BOS and its
 * thinking-disabled prefix is `<think>\n\n</think>\n\n`. Using the wrong
 * one still "works" superficially but degrades instruction following and
 * breaks the strict-prefix property the live prefill cache relies on. */
const LFM3_BOS: &str = "<|startoftext|>";
const LFM3_EMPTY_THINK: &str = "<think></think>\n";
const QWEN_EMPTY_THINK: &str = "<think>\n\n</think>\n\n";

/// Render `messages` as the active model's ChatML dialect. Every turn
/// becomes `<|im_start|>role\ncontent<|im_end|>\n`; assistant turns carry
/// the dialect's empty think block after the role line. The array must
/// end with the user message to answer.
///
/// `final_request = false` (prefill ping): the trailing user turn stays
/// open (no <|im_end|>), so the text-so-far is a strict token-prefix of
/// the final request. `final_request = true` closes it and appends the
/// assistant generation prompt.
fn render_prompt(messages: &[Value], final_request: bool, style: PromptStyle) -> String {
    let (bos, empty_think) = match style {
        PromptStyle::Lfm3 => (LFM3_BOS, LFM3_EMPTY_THINK),
        PromptStyle::Qwen35 => ("", QWEN_EMPTY_THINK),
    };
    let mut s = String::from(bos);
    let n = messages.len();
    for (i, m) in messages.iter().enumerate() {
        let role = m["role"].as_str().unwrap_or("user");
        let content = m["content"].as_str().unwrap_or("");
        s.push_str(IM_START);
        s.push_str(role);
        s.push('\n');
        if role == "assistant" {
            s.push_str(empty_think);
        }
        s.push_str(content);
        let last = i + 1 == n;
        if !(!final_request && last) {
            s.push_str(IM_END);
            s.push('\n');
        }
    }
    if final_request {
        s.push_str(IM_START);
        s.push_str("assistant\n");
        s.push_str(empty_think);
    }
    s
}

/* ================================================================ */
/* tool-calling prompt protocol (Phase 2)                           */
/* ================================================================ */

/// A tool as advertised to the model in the system prompt.
#[derive(Clone, Debug)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters_schema: Value,
}

/// Verbatim port of ZeroClaw's `TOOL_CALL_PROTOCOL_INSTRUCTIONS`
/// (zeroclaw-runtime/src/agent/tool_call_format.rs:39-58), including the
/// trailing blank line. Tag literals are referenced from the vendored
/// parser's constants so no raw tag text lives in this source file; the
/// pinned test asserts the exact bytes.
fn tool_call_protocol_instructions() -> String {
    format!(
        "## Tool Use Protocol\n\n\
         To use a tool, wrap a JSON object in {open}{close} tags:\n\n\
         ```\n{open}\n\
         {{\"name\": \"tool_name\", \"arguments\": {{\"param\": \"value\"}}}}\n\
         {close}\n\
         ```\n\n\
         CRITICAL: Output actual {open} tags\u{2014}never describe steps or give examples.\n\n\
         Example: User says something that needs a tool. You MUST respond with a real call naming one of your available tools:\n\
         {open}\n\
         {{\"name\": \"tool_name\", \"arguments\": {{\"param\": \"value\"}}}}\n\
         {close}\n\n\
         You may use multiple tool calls in a single response. After tool execution, results appear in {result} tags. Continue reasoning with the results until you can give a final answer.\n\n\
         Persistent memory: personal facts the user has shared (preferences, plans, dates, passwords, notes) are saved in your memory and survive between sessions. When asked about anything personal, call memory_recall first â€” never claim you don't know without checking.\n\n\
         Gated tools: their first call only validates the action and announces the plan â€” it does NOT execute, and the result starts with NOT EXECUTED â€” CONFIRMATION REQUIRED. Tell the user exactly what will happen and wait for a clear yes; only after the user confirms, call the same tool again with identical arguments and it will execute. If the user declines or changes the request, do not call it again.\n\n",
        open = toolparse::TOOL_CALL_OPEN,
        close = toolparse::TOOL_CALL_CLOSE,
        result = toolparse::TOOL_RESULT_OPEN,
    )
}

/// The tool-calling prompt block: the ZeroClaw protocol instructions
/// (verbatim port of `TOOL_CALL_PROTOCOL_INSTRUCTIONS`,
/// zeroclaw-runtime/src/agent/tool_call_format.rs:39-58) plus two rules
/// of our own appended after it â€” persistent memory (v1.2) and gated
/// tools (v2.5) â€” then the `### Available Tools` listing (ZeroClaw's
/// `build_tool_instructions` shape, zeroclaw-runtime/src/agent/loop_.rs:
/// 1358-1383), with specs sorted by name so the system prompt is
/// byte-stable for the KV cache.
pub fn tools_protocol_block(specs: &[ToolSpec]) -> String {
    use std::fmt::Write as _; // String takes fmt::Write, not the io::Write in scope above
    if specs.is_empty() {
        return String::new();
    }
    let mut sorted: Vec<&ToolSpec> = specs.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    let mut s = String::from("\n");
    s.push_str(&tool_call_protocol_instructions());
    s.push_str("### Available Tools\n\n");
    for spec in sorted {
        let _ = writeln!(
            s,
            "**{}**: {}\nCall arguments: `{}`\n",
            spec.name,
            spec.description,
            compact_args_example(&spec.parameters_schema)
        );
    }
    s
}

/// One compact example of a tool's call arguments, rendered from its
/// JSON schema. Live evidence (benchmark 2026-11-15/16): the model reads
/// a raw schema dump as DATA to echo back ("properties.app") and burns
/// 2-4 rounds repairing the shape; a single canonical example removes
/// the ambiguity. Required keys come first (schema/BTreeMap order among
/// equals), then the optional ones.
fn compact_args_example(schema: &Value) -> String {
    let Some(props) = schema.get("properties").and_then(Value::as_object) else {
        return "{}".to_string();
    };
    let required: std::collections::HashSet<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut entries: Vec<(bool, usize, &String)> = props
        .keys()
        .enumerate()
        .map(|(i, k)| (required.contains(k.as_str()), i, k))
        .collect();
    entries.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let parts: Vec<String> = entries
        .into_iter()
        .map(|(_, _, k)| format!("\"{k}\": {}", placeholder_for(&props[k])))
        .collect();
    format!("{{{}}}", parts.join(", "))
}

/// The example value for one schema property: enum values joined with
/// '|' inside a quoted string, strings as "...", numbers as 0,
/// booleans as false, arrays as [], objects as {}. Unknown/absent types
/// fall back to a string placeholder (the least surprising example for
/// an LLM).
fn placeholder_for(schema: &Value) -> String {
    if let Some(vals) = schema.get("enum").and_then(Value::as_array) {
        let joined: Vec<&str> = vals.iter().filter_map(Value::as_str).collect();
        if !joined.is_empty() {
            return format!("\"{}\"", joined.join("|"));
        }
    }
    match schema.get("type").and_then(Value::as_str) {
        Some("integer") | Some("number") => "0".to_string(),
        Some("boolean") => "false".to_string(),
        Some("array") => "[]".to_string(),
        Some("object") => "{}".to_string(),
        _ => "\"...\"".to_string(),
    }
}

/// Tools are always on (open decision 4, resolved 2026-11-13); the
/// `--no-tools` flag or `MOON_NO_TOOLS=1` drops the protocol block so the
/// assistant behaves exactly as before tool calling existed.
pub fn tools_enabled(no_tools_flag: bool) -> bool {
    !no_tools_flag && std::env::var("MOON_NO_TOOLS").is_err()
}

/// System prompt for a history seed: the `base` persona plus the tool
/// protocol block when tools are on. Called once at seed time â€” the system
/// turn never changes mid-session, keeping the KV-cache prefix stable.
/// Specs come from the tool registry (src/tools.rs), the single owner of
/// the tool list.
pub fn system_prompt_with_tools(base: &str, tools_on: bool, user_hint: &str) -> String {
    let mut s = String::from(base);
    if tools_on {
        s.push_str(&tools_protocol_block(&tools::registry().specs()));
        /* Workflow skill is chosen once at seed time from the first user
         * text (or the generic voice skill when there is none yet), so the
         * system message stays a stable KV-cache prefix. */
        let skill = if user_hint.is_empty() {
            Some(crate::skills::voice_skill())
        } else {
            crate::skills::skill_for(user_hint)
        };
        if let Some(skill) = skill {
            s.push_str("\n\n");
            s.push_str(skill);
        }
    }
    s
}

/* ================================================================ */
/* agent loop (Phase 4): stream -> parse -> dispatch -> results      */
/* ================================================================ */

/// Tool-round budget per turn (ZeroClaw's `DEFAULT_MAX_TOOL_ITERATIONS`).
pub const MAX_TOOL_ITERATIONS: usize = 10;
/// Malformed tool-call retries per turn (ZeroClaw's number).
pub const MAX_MALFORMED_RETRIES: usize = 2;
/// Token-cap continuations per turn (plan P1): a reply the server
/// stopped at `finish_reason == "length"` with zero tool calls is a
/// mid-sentence fragment, not an answer; one corrective continuation
/// is allowed before the fragment becomes the (honest, capped) final
/// reply instead of looping forever.
pub const MAX_LENGTH_CONTINUATIONS: usize = 1;
/// Action nudges per turn: when the user asked for an ACTION but the model
/// answered in words without calling any tool (live evidence 2026-11-23:
/// "Close Chrome" -> "I'm closing Chrome now." with nothing executed; the
/// same input flips between a real call and narration from run to run), one
/// nudged retry makes the call. Bounded so a request no tool can serve
/// still ends in words.
pub const MAX_ACTION_NUDGES: usize = 1;

/// Leading words skipped before the verb check ("can you close chrome").
const ACTION_FILLERS: &[&str] = &[
    "please", "hey", "igris", "okay", "ok", "so", "now", "just", "can", "could", "would", "will",
    "you", "kindly", "go", "and", "then",
];

/// Verbs that make an utterance an action request (goal.md categories 1-8).
/// Informational questions (what/how/why/who/explain) are deliberately absent:
/// they are allowed to be answered in plain words.
const ACTION_VERBS: &[&str] = &[
    "open",
    "launch",
    "start",
    "run",
    "close",
    "quit",
    "kill",
    "stop",
    "switch",
    "focus",
    "minimize",
    "maximize",
    "lock",
    "turn",
    "set",
    "increase",
    "decrease",
    "raise",
    "lower",
    "mute",
    "unmute",
    "take",
    "capture",
    "screenshot",
    "play",
    "pause",
    "resume",
    "skip",
    "next",
    "previous",
    "create",
    "rename",
    "copy",
    "move",
    "delete",
    "remove",
    "find",
    "search",
    "read",
    "list",
    "show",
    "check",
    "inspect",
    "download",
    "add",
    "remember",
    "remind",
    "save",
    "write",
    "shut",
    "shutdown",
    "restart",
    "enable",
    "disable",
    "clean",
    "empty",
    "organize",
    "install",
];

/// True when the utterance asks IGRIS to DO something (first real word is an
/// action verb). Pure and cheap; STT punctuation/capitalisation is ignored.
pub fn is_action_request(text: &str) -> bool {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_ascii_lowercase())
        .find(|w| !ACTION_FILLERS.contains(&w.as_str()))
        .is_some_and(|w| ACTION_VERBS.contains(&w.as_str()))
}

/// Narrow signals used only to spare clarifications/limitations from the
/// action nudge. Unsupported completion claims are checked separately.
fn is_clarification_or_limitation(reply: &str) -> bool {
    let text = reply.to_ascii_lowercase().replace('\u{2019}', "'");
    // Missing-information questions/requests must start a sentence, not
    // merely occur as explanatory prose ("crates, which implement ...").
    text.split_inclusive(['.', '!', '?', '\n']).any(|sentence| {
        let sentence = sentence.trim();
        let question = sentence.ends_with('?')
            && [
                "which ",
                "what ",
                "where ",
                "how should ",
                "how would ",
                "can you tell me ",
                "could you tell me ",
            ]
            .iter()
            .any(|prefix| sentence.starts_with(prefix));
        question
            || [
                "which ",
                "what path",
                "what file",
                "what folder",
                "what directory",
                "what name",
                "what should",
                "where should",
                "where do",
                "where would",
                "please specify",
                "please provide",
                "please tell me",
                "can you specify",
                "can you provide",
                "could you specify",
                "could you provide",
                "i need ",
            ]
            .iter()
            .any(|prefix| sentence.starts_with(prefix))
    }) || [
        "i can't",
        "i cannot",
        "i couldn't",
        "i don't have",
        "unable to",
        "not available",
        "not supported",
        "failed",
        "not executed",
        "confirmation required",
    ]
    .iter()
    .any(|s| text.contains(s))
}

fn claims_action_completion(reply: &str) -> bool {
    static CLAIM: OnceLock<regex::Regex> = OnceLock::new();
    let text = reply.replace('\u{2019}', "'");
    CLAIM.get_or_init(|| regex::Regex::new(concat!(
        r"(?im)(?:^|[.!]\s+)(?:okay[,!]\s*|sure[,!]\s*)?(?:",
        r"done\b|(?:now\s+)?playing\b|(?:it's|it is)\s+(?:now\s+)?playing\b|",
        r"(?:created|saved|written)\b|(?:i\s+(?:have\s+)?|i've\s+|successfully\s+)",
        r"(?:created|saved|written|opened|closed|deleted|moved|copied|started|launched|played)\b|",
        r"(?:i'm|i am|i'll|i will)\s+(?:now\s+)?(?:creating|saving|writing|opening|closing|playing|starting|launching|",
        r"create|save|write|open|close|play|start|launch)\b|",
        r"(?:the\s+|your\s+)?(?:file|report|summary|readme|video|song|music|chrome|browser)\b",
        r"(?:\s+[\w./:\\-]+)?\s+(?:has been|was|is|are)\s+(?:now\s+)?",
        r"(?:created|saved|written|open|closed|playing|started)\b)"
    )).expect("static completion pattern")).is_match(&text)
}

fn requests_file_write(request: &str) -> bool {
    static WRITE: OnceLock<regex::Regex> = OnceLock::new();
    static UNCERTAIN: OnceLock<regex::Regex> = OnceLock::new();
    let request = request.replace('\u{2019}', "'");
    // This is a nudge, not an intent planner. Abstain on negation or a
    // condition anywhere in the request rather than force a guessed write.
    if !is_action_request(&request)
        || UNCERTAIN.get_or_init(|| regex::Regex::new(
            r"(?i)\b(?:no|not|never|without|avoid|if|unless|when)\b|\b\w+n't\b|\bonly\s+(?:after|once)\b"
        ).expect("static uncertain write pattern")).is_match(&request)
    {
        return false;
    }
    WRITE.get_or_init(|| regex::Regex::new(
        r"(?i)\b(?:create|write|save)\b[^.!?\n]{0,160}\b(?:file|report|summary|document|\.txt|\.md)\b"
    ).expect("static file request pattern")).is_match(&request)
}

fn claims_file_write(reply: &str) -> bool {
    let text = reply.to_ascii_lowercase();
    [
        "created", "saved", "written", "creating", "saving", "writing", "create", "save", "write",
    ]
    .iter()
    .any(|w| text.contains(w))
        && [
            "file", "report", "summary", "readme", ".txt", ".md", ".toml",
        ]
        .iter()
        .any(|w| text.contains(w))
}

/// Focus only unmistakably local file tasks. Remote or mixed requests keep
/// the full registry so research-and-save workflows are not accidentally cut off.
fn local_file_task(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    let local = [
        "current workspace",
        "local file",
        "local project",
        "readme",
        "cargo.toml",
    ]
    .iter()
    .any(|s| t.contains(s));
    let file = [
        "file",
        "folder",
        "readme",
        "cargo.toml",
        "directory",
        "report",
    ]
    .iter()
    .any(|s| t.contains(s));
    let mixed = [
        "http:",
        "https:",
        "www.",
        "github",
        "internet",
        "online",
        "web",
        "browser",
        "youtube",
        "spotify",
        "search engine",
        "download",
        "screenshot",
        "volume",
        "music",
        "run ",
        "execute",
        "install",
        "remember",
        "remind",
        "email",
        "launch",
        "close ",
    ]
    .iter()
    .any(|s| t.contains(s));
    // Uncertain or non-file actions keep the full registry. In particular,
    // "read README and open Calculator" must not hide open_app. Even a
    // potentially local search may need tools outside the focused subset.
    let other_action = t.split(|c: char| !c.is_alphanumeric()).any(|word| {
        (ACTION_VERBS.contains(&word)
            && ![
                "create", "rename", "copy", "move", "delete", "remove", "find", "read", "list",
                "save", "write", "inspect", "check", "show",
            ]
            .contains(&word))
            || [
                "calculate",
                "compute",
                "research",
                "latest",
                "news",
                "weather",
                "time",
                "date",
                "tell",
                "recall",
                "translate",
                "explain",
                "maybe",
                "perhaps",
            ]
            .contains(&word)
    });
    local && file && !mixed && !other_action
}

/// Check a single, explicitly named output folder before a local write. This
/// only rejects mismatches; it never rewrites paths or guesses a destination.
fn file_destination_error(request: &str, call: &toolparse::ParsedToolCall) -> Option<String> {
    if !local_file_task(request) || !matches!(call.name.as_str(), "write_file" | "replace_file") {
        return None;
    }
    static WRITE: OnceLock<regex::Regex> = OnceLock::new();
    static FOLDER: OnceLock<regex::Regex> = OnceLock::new();
    let write = WRITE.get_or_init(|| regex::Regex::new(r"(?i)\b(?:create|write|save)\b").unwrap());
    let matches: Vec<_> = write.find_iter(request).collect();
    if matches.len() != 1 {
        return None;
    }
    let destination = &request[matches[0].end()..];
    let folder = FOLDER.get_or_init(|| {
        regex::Regex::new(
            r"(?i)\b(?:in|inside|under|into|to)\s+(?:the\s+)?([a-z0-9_-]+)\s+folder\b",
        )
        .unwrap()
    });
    let folders: Vec<_> = folder.captures_iter(destination).collect();
    if folders.len() != 1 {
        return None;
    }
    let expected = &folders[0][1];
    let path = call.arguments.get("path")?.as_str()?;
    let parent = std::path::Path::new(path).parent()?.file_name()?.to_str()?;
    if parent.eq_ignore_ascii_case(expected) {
        return None;
    }
    Some(format!(
        "Not executed: the user requested the '{expected}' folder, but '{path}' is directly in '{parent}'. Use the requested output folder, preserve the filename, and do not overwrite an existing file."
    ))
}

fn turn_tool_specs(specs: Vec<ToolSpec>, user_text: &str) -> Vec<ToolSpec> {
    if !local_file_task(user_text) {
        return specs;
    }
    specs
        .into_iter()
        .filter(|s| {
            matches!(
                s.name.as_str(),
                "workspace_info"
                    | "list_dir"
                    | "list_files"
                    | "file_search"
                    | "content_search"
                    | "read_file"
                    | "write_file"
                    | "replace_file"
                    | "create_folder"
                    | "file_metadata"
                    | "copy_files"
                    | "delete_file"
                    | "find_duplicates"
            )
        })
        .collect()
}

/// Add workflow guidance to a request copy, never the durable conversation
/// or system seed. Re-select from this utterance on every turn (voice sessions
/// often start with an unrelated task). Tool results remain in their order.
fn turn_messages(history: &[Value], user_text: &str) -> Vec<Value> {
    let mut msgs = history.to_vec();
    if local_file_task(user_text) {
        let all = tools::registry().specs();
        let full_block = tools_protocol_block(&all);
        let focused_block = tools_protocol_block(&turn_tool_specs(all, user_text));
        for message in msgs.iter_mut().filter(|m| m["role"] == "system") {
            if let Some(content) = message["content"].as_str() {
                message["content"] =
                    Value::String(content.replacen(&full_block, &focused_block, 1));
            }
        }
    }
    if let Some(message) = msgs.iter_mut().rev().find(|m| m["role"] == "user") {
        if let Some(content) = message["content"].as_str() {
            let skill = crate::skills::skill_for(user_text).unwrap_or("");
            message["content"] = Value::String(format!(
                "{content}\n\n[Current-turn workflow]\n\
                 {skill}\n\
                 Complete all requested steps using actual tool results. Do not claim \
                 success before execution, after an error, or from an armed plan. A search \
                 is not playback; a read is not a write. Report partial success and failures \
                 separately. Ask for missing details rather than inventing arguments. \
                 For confirmation-required results, describe the plan and wait for the user."
            ));
        }
    }
    msgs
}

/// Loop bookkeeping for one agent turn: the iteration budget, the
/// malformed-retry budget, the validation-streak escalation (v3
/// hardening), and the task-class budget (plan P3 item 9), kept pure so
/// the caps are unit-testable without a live server.
pub struct AgentLoopState {
    pub rounds: usize,
    pub retries: usize,
    /// Consecutive rounds whose calls were ALL rejected before any
    /// execution (unknown name / wrong-typed args / refused plan).
    /// Domain errors never count â€” a real result must be allowed to end
    /// in a plain-words answer.
    pub invalid_streak: usize,
    /// Whether a tool body actually ran (including domain errors).
    /// Validation failures, budget refusals and armed plans do not count.
    pub executed_any: bool,
    /// At least one tool body returned success, not merely an armed plan.
    pub succeeded_any: bool,
    /// A successful read/search is not evidence of file creation.
    pub wrote_file: bool,
    pub browser_used: bool,
    /// browser_media reports an observed PLAYING state, unlike navigation.
    pub browser_playback_verified: bool,
    /// A gated plan awaits a later user turn; never nudge it into execution.
    pub awaiting_confirmation: bool,
    /// Token-cap continuations used this turn (plan P1): a reply the
    /// server stopped at `finish_reason == "length"` with zero tool
    /// calls is a mid-sentence fragment, not an answer; see
    /// [`AgentLoopState::truncation_verdict`].
    pub continuations: usize,
    /// Task-class budget (plan P3 item 9): caps for rounds / tool
    /// calls / web calls. [`crate::budget::Budget::simple`] is the
    /// historical default, so a turn that never sets it behaves exactly
    /// as before.
    pub budget: crate::budget::Budget,
    /// Tool calls dispatched this turn, parallel fan-out included.
    pub tool_calls_used: usize,
    /// Page-fetching calls (web_fetch + web_search) dispatched this
    /// turn - the web budget's counter.
    pub web_calls_used: usize,
    /// Tools that reported a definitive unsupported-capability error
    /// this turn: further calls get a deterministic refusal without
    /// dispatch (plan P3 item 9's "stop retrying after a definitive
    /// unsupported-capability error").
    pub blocked_tools: Vec<String>,
    /// Delivery-deadline notices already injected (2-rounds-left,
    /// last-round); each fires at most once per turn.
    pub deadline_notices_given: (bool, bool),
    /// Action nudges used this turn; see [`MAX_ACTION_NUDGES`].
    pub action_nudges: usize,
}

impl AgentLoopState {
    pub fn new() -> Self {
        AgentLoopState {
            rounds: 0,
            retries: 0,
            invalid_streak: 0,
            executed_any: false,
            succeeded_any: false,
            wrote_file: false,
            browser_used: false,
            browser_playback_verified: false,
            awaiting_confirmation: false,
            continuations: 0,
            budget: crate::budget::Budget::simple(),
            tool_calls_used: 0,
            web_calls_used: 0,
            blocked_tools: Vec::new(),
            deadline_notices_given: (false, false),
            action_nudges: 0,
        }
    }

    /// Start the next streamed round; `false` once the iteration budget
    /// is exhausted. The cap is the task class's `max_rounds` (the
    /// default equals [`MAX_TOOL_ITERATIONS`]).
    pub fn next_round(&mut self) -> bool {
        if self.rounds >= self.budget.max_rounds {
            return false;
        }
        self.rounds += 1;
        true
    }

    /// The delivery-deadline notice to inject at this round's start, if
    /// any (plan P3 item 9). Live evidence (S3-11C, S3-13C, S5-20C): the
    /// model investigates honestly to the round cap and never delivers.
    /// Two rounds out it is told to start delivering; one round out,
    /// that the next round is its last. Each notice fires at most once.
    pub fn round_start_notice(&mut self) -> Option<String> {
        let remaining = self.budget.max_rounds.saturating_sub(self.rounds);
        if remaining == 2 && !self.deadline_notices_given.0 {
            self.deadline_notices_given.0 = true;
            return Some(
                "BUDGET: 2 tool rounds left for this task. Stop gathering evidence; \
                 start delivering - give the final answer or write the requested \
                 file with what you already have."
                    .to_string(),
            );
        }
        if remaining == 1 && !self.deadline_notices_given.1 {
            self.deadline_notices_given.1 = true;
            return Some(
                "BUDGET: this is your LAST tool round. Deliver the final answer \
                 immediately after it - no new investigations."
                    .to_string(),
            );
        }
        None
    }

    /// Budget decision for one parsed tool call, BEFORE dispatch:
    /// `Err(refusal_text)` = the call must not run (blocked tool, spent
    /// web budget, spent tool-call budget) and the refusal becomes its
    /// tool_result; `Ok(())` = dispatch, and the call is counted.
    pub fn decide_call(&mut self, name: &str) -> Result<(), String> {
        if self.blocked_tools.iter().any(|t| t == name) {
            return Err(format!(
                "{name} reported itself unavailable on this system and was already \
                 reported once. Do not call it again - deliver the answer from \
                 other evidence."
            ));
        }
        let b = self.budget;
        if crate::budget::is_web_tool(name) && self.web_calls_used >= b.max_web_calls {
            return Err(format!(
                "Web budget for this task is spent ({}/{} web calls). Work with \
                 the evidence already collected and deliver the answer now.",
                self.web_calls_used, b.max_web_calls
            ));
        }
        if self.tool_calls_used >= b.max_tool_calls {
            return Err(format!(
                "Tool-call budget for this task is spent ({}/{} calls). Deliver \
                 the final answer now.",
                self.tool_calls_used, b.max_tool_calls
            ));
        }
        self.tool_calls_used += 1;
        if crate::budget::is_web_tool(name) {
            self.web_calls_used += 1;
        }
        Ok(())
    }

    /// After a dispatched round: block every tool whose result was a
    /// definitive unsupported-capability error and return one corrective
    /// line naming them (None when nothing new was blocked). Blocking
    /// takes effect from the NEXT round - a parallel batch already in
    /// flight runs to completion.
    pub fn unsupported_verdict(&mut self, outcomes: &[ToolOutcome]) -> Option<String> {
        let mut newly: Vec<String> = Vec::new();
        for o in outcomes {
            if o.status == "error"
                && o.output.starts_with(crate::budget::UNSUPPORTED_PREFIX)
                && !self.blocked_tools.iter().any(|t| *t == o.name)
                && !newly.iter().any(|t| *t == o.name)
            {
                newly.push(o.name.clone());
            }
        }
        if newly.is_empty() {
            return None;
        }
        self.blocked_tools.extend(newly.iter().cloned());
        let names = newly.join(", ");
        Some(format!(
            "Note: {names} reported this capability as unavailable on this system. \
             Do not call it again this task - answer from other evidence."
        ))
    }

    /// Verdict for a streamed reply that parsed to zero tool calls.
    /// `Some(corrective_user_message)` = append it to history and retry;
    /// `None` = treat the reply as the final plain answer. A reply WITH
    /// calls resets the retry budget (the model found the format again).
    pub fn malformed_verdict(
        &mut self,
        raw: &str,
        calls: &[toolparse::ParsedToolCall],
    ) -> Option<String> {
        if !calls.is_empty() {
            self.retries = 0;
            return None;
        }
        let issue = toolparse::detect_tool_call_parse_issue(raw, calls)?;
        if self.retries >= MAX_MALFORMED_RETRIES {
            return None;
        }
        self.retries += 1;
        Some(format!(
            "Your last response tried to use a tool but was malformed ({issue}). \
             Reply with exactly one JSON object inside one tool-call tag pair, \
             naming one of your available tools, or answer in plain words."
        ))
    }

    /// Verdict for a zero-call reply that carries the model's native DSML
    /// envelope on a round where nothing has executed yet
    /// (`executed_any == false`). Live evidence (2026-11-15): a first
    /// round of prose + a MANGLED DSML envelope parses to zero calls, is
    /// NOT flagged by the issue detector (it only catches DSML when the
    /// response OPENS with the envelope), and silently becomes the final
    /// answer — raw tags streamed to the user, nothing armed. The
    /// prose-echo exemption exists for rounds after a success; before
    /// any execution there is no answer to protect. Shares the malformed
    /// retry budget, and the retry round is grammar-forced by the loop.
    pub fn dsml_drift_verdict(&mut self, raw: &str) -> Option<String> {
        if self.executed_any
            || !raw.contains(toolparse::DSML_OPEN)
            || toolparse::looks_like_tool_protocol_example(raw)
            || self.retries >= MAX_MALFORMED_RETRIES
        {
            return None;
        }
        self.retries += 1;
        Some(
            "Your last response used your native DSML envelope format, which \
             cannot be dispatched here. Reply with exactly one JSON object \
             inside one tool-call tag pair, naming one of your available \
             tools, or answer in plain words."
                .to_string(),
        )
    }

    /// One unconstrained retry for narration or an unsupported completion.
    /// Questions and honest limitations can end the turn without a tool.
    pub fn action_verdict(&mut self, user_text: &str, reply: &str) -> Option<String> {
        let unsupported = self.unsupported_completion(reply);
        let missing_file = requests_file_write(user_text)
            && !self.wrote_file
            && !self.awaiting_confirmation
            && !is_clarification_or_limitation(reply);
        if self.action_nudges >= MAX_ACTION_NUDGES
            || (!unsupported
                && !missing_file
                && (self.executed_any
                    || self.awaiting_confirmation
                    || !is_action_request(user_text)
                    || is_clarification_or_limitation(reply)))
        {
            return None;
        }
        self.action_nudges += 1;
        let missing_step = if missing_file {
            "The requested file has not been saved. Call write_file with the requested path and content after reading the sources; describing the report is not saving it.\n"
        } else {
            ""
        };
        Some(format!(
            "The current request is: {}\n\
             {missing_step}Your claimed completion must be supported \
             by successful tool results. Use a matching tool-call envelope if the next step is clear. If a required detail is missing, \
             ask a brief clarification; if unavailable or failed, explain that honestly. \
             An armed plan is NOT executed: ask for confirmation and wait for the next \
             user turn. Do not claim completion or repeat a failed call unchanged.",
            user_text.trim()
        ))
    }

    fn record_outcomes(&mut self, outcomes: &[ToolOutcome]) {
        use crate::tools::DispatchPhase;
        self.executed_any |= outcomes.iter().any(|o| o.phase == DispatchPhase::Ran);
        self.succeeded_any |= outcomes
            .iter()
            .any(|o| o.phase == DispatchPhase::Ran && o.status == "ok");
        self.wrote_file |= outcomes.iter().any(|o| {
            o.phase == DispatchPhase::Ran
                && o.status == "ok"
                && matches!(o.name.as_str(), "write_file" | "replace_file")
        });
        self.browser_used |= outcomes.iter().any(|o| o.name.starts_with("browser_"));
        for o in outcomes {
            if o.name == "browser_media" && o.phase == DispatchPhase::Ran && o.status == "ok" {
                self.browser_playback_verified =
                    o.output.lines().any(|line| line.trim() == "PLAYING");
            }
        }
        self.awaiting_confirmation |= outcomes.iter().any(|o| o.phase == DispatchPhase::Armed);
    }

    /// Conservative backstop, not a general semantic verifier: only obvious
    /// completion/narration claims with no successful execution are caught.
    fn unsupported_completion(&self, reply: &str) -> bool {
        claims_action_completion(reply)
            && (!self.succeeded_any
                || (!self.wrote_file && claims_file_write(reply))
                || (self.browser_used
                    && !self.browser_playback_verified
                    && reply.to_ascii_lowercase().contains("playing")))
    }

    fn unverified_reply(&self) -> &'static str {
        if self.awaiting_confirmation {
            "The action has not executed; it still needs your confirmation."
        } else if self.executed_any {
            "The tool results don't confirm that completion. I can't report it as done."
        } else {
            "I haven't executed that action, so I can't confirm completion."
        }
    }

    /// Verdict for a zero-call reply whose stream ended at the token cap
    /// (`finish_reason == "length"`, plan P1). Live evidence (benchmark
    /// 2026-11-16, S5-19 twice): the fragment streamed to the user as if
    /// it were the final answer, mid-sentence, with the requested report
    /// never produced. Checked AFTER the malformed and DSML verdicts in
    /// the zero-calls path — a cut-off envelope is a parse issue first.
    /// One corrective continuation per turn (`MAX_LENGTH_CONTINUATIONS`);
    /// after that the fragment becomes the final reply so the turn stays
    /// bounded.
    pub fn truncation_verdict(&mut self, stop: Option<&str>) -> Option<String> {
        if stop != Some("length") || self.continuations >= MAX_LENGTH_CONTINUATIONS {
            return None;
        }
        self.continuations += 1;
        Some(
            "Your last response was cut off by the length limit before it finished \
             and was not shown to the user. If a tool call was pending, emit the \
             complete tool-call envelope now; otherwise give the complete answer \
             again, briefly enough to finish within the limit."
                .to_string(),
        )
    }

    /// What to do after a dispatched round (v3 hardening). Live evidence
    /// (2026-11-15): when a round's calls all fail validation â€” the
    /// schema-echo/alias-mangling defect class, which PARSES so the
    /// malformed path never fires â€” the model, given only the error
    /// results, drifts to a prose question and the turn ends with zero
    /// progress. The escalation ladder:
    ///
    /// streak 1 â†’ one free corrective retry round (unconstrained: the
    /// model may legitimately answer in plain words, e.g. when the user
    /// never said which file to delete);
    /// streak 2 â†’ grammar-force the next round, making echoed/wrong-typed
    /// argument shapes unrepresentable (the tool-call grammar admits only
    /// schema-typed values);
    /// streak â‰¥ 3 â†’ stand down: forcing failed to resolve it, so stop
    /// spending rounds on constraints and let the model speak or the
    /// iteration budget end the turn.
    pub fn validation_verdict(&mut self, outcomes: &[ToolOutcome]) -> ValidationStep {
        let all_invalid = !outcomes.is_empty()
            && outcomes
                .iter()
                .all(|o| o.phase == crate::tools::DispatchPhase::Invalid);
        if !all_invalid {
            /* a mix, an armed announce, or a real execution: the round
             * made progress (or got a real result) â€” reset the streak */
            self.invalid_streak = 0;
            return ValidationStep::None;
        }
        self.invalid_streak += 1;
        match self.invalid_streak {
            1 => {
                let first = outcomes[0].output.clone();
                ValidationStep::Corrective(format!(
                    "Every tool call this round was rejected before anything executed ({first}). \
                     Reply with one corrected tool call in the canonical JSON envelope, or, \
                     if you cannot determine the correct arguments, answer in plain words."
                ))
            }
            2 => ValidationStep::ForceGrammar,
            _ => ValidationStep::None,
        }
    }
}

/// The agent loop's decision after a round whose calls were all
/// rejected before execution â€” see
/// [`AgentLoopState::validation_verdict`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationStep {
    /// Results message alone; the next round is unconstrained.
    None,
    /// Append the corrective note to the results message; the next
    /// round stays unconstrained (the model may answer in plain words).
    Corrective(String),
    /// Grammar-force the next round: shapes that failed twice must
    /// become unrepresentable.
    ForceGrammar,
}

/// One tool call outcome, including failures and unexecuted armed plans.
#[derive(Clone)]
pub struct ToolOutcome {
    pub name: String,
    pub status: String, // "ok" | "error"
    pub output: String,
    /// Which path the call took (v3 hardening): rounds where every call
    /// died before execution drive the escalation ladder.
    pub phase: crate::tools::DispatchPhase,
}

/// One tool_result block inside the results user message (the shape the
/// protocol block promises: results appear in tool_result tags).
pub fn tool_result_block(name: &str, status: &str, output: &str) -> String {
    format!(
        "{}\n{}\n{}\n",
        toolparse::TOOL_RESULT_OPEN,
        json!({"name": name, "status": status, "result": output}),
        toolparse::TOOL_RESULT_CLOSE
    )
}

/// The user message that carries tool results back to the model: a
/// stable `[Tool results]` carrier prefix plus one tool_result block per
/// executed call. Plain appended text â€” `render_prompt` needs no change
/// and the KV-cache prefix stays stable.
pub fn tool_results_user_message(outcomes: &[ToolOutcome]) -> String {
    let mut s = String::from("[Tool results]\n");
    for o in outcomes {
        s.push_str(&tool_result_block(&o.name, &o.status, &o.output));
    }
    s.push_str(
        "Ground the answer in these results: an error is failure, and an armed plan is \
         NOT EXECUTED and requires user confirmation. A successful intermediate step \
         does not complete the remaining requested steps. Report what actually succeeded \
         and what remains; never infer file creation from a read or playback from search.\n",
    );
    s
}

fn repeated_outcome(previous: &ToolOutcome) -> ToolOutcome {
    let mut outcome = previous.clone();
    outcome.output.push_str(
        "\n(already attempted earlier in this turn; original status and result unchanged - do not repeat this call)",
    );
    outcome
}

/// Collapse a parsed call list down to unique calls: a degenerate model
/// reply can loop its envelope several times, and executing the same
/// call twice would, e.g., open the app twice. Signature = name +
/// canonicalized (key-sorted) arguments, using upstream's canonicalizer.
fn call_signature(call: &toolparse::ParsedToolCall) -> (String, String) {
    (
        call.name.clone(),
        toolparse::canonicalize_json_for_tool_signature(&call.arguments).to_string(),
    )
}

pub fn dedup_tool_calls(calls: Vec<toolparse::ParsedToolCall>) -> Vec<toolparse::ParsedToolCall> {
    let mut seen: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
    let mut unique = Vec::with_capacity(calls.len());
    for call in calls {
        if seen.insert(call_signature(&call)) {
            unique.push(call);
        }
    }
    unique
}

/// What to do when a streamed round fails before producing usable text
/// (plan P1 recovery ladder). One bounded recovery each for the two
/// transport-level failure classes; anything else propagates.
enum RoundRetry {
    None,
    /// The prompt outgrew the model context (HTTP 400): shrink the
    /// middle history and retry the same round once.
    Compact,
    /// The connection to llama-server died ("Peer disconnected", etc.,
    /// benchmark 2026-11-16, S2-7/S2-8): re-spawn the server and retry
    /// the same round once.
    Reconnect,
}

/// Transport-level failures between IGRIS and llama-server — the shared
/// server died or the socket dropped. These warrant ONE
/// `ensure_server(false)` retry. Deliberately NOT matched by "timed
/// out": a slow stream is still making progress, and restarting it
/// would replay the generation from scratch.
fn is_transport_error(msg: &str) -> bool {
    let m = msg.to_lowercase();
    [
        "peer disconnected",
        "connection refused",
        "connection reset",
        "broken pipe",
        "os error 10054",
        "os error 10061",
    ]
    .iter()
    .any(|s| m.contains(s))
}

/// The server rejected the request outright (HTTP 400): in practice the
/// rendered prompt outgrew the model context after heavy web rounds
/// (benchmark 2026-11-16, S3-12/S4-16, reproducible). Matched in two
/// shapes: our own formatter's and ureq's Error::StatusCode Display —
/// the latter only if a call site ever bypasses the status checks.
fn is_context_overflow(msg: &str) -> bool {
    msg.starts_with("llama-server error 400") || msg.contains("http status: 400")
}

/// One-shot recovery for a prompt that outgrew the model context (plan
/// P1): keep the system seed (0) and the original user request (1)
/// verbatim, shrink every middle message to a bounded digest, and bound
/// the kept tail too. The tail's tool-result payloads (a parallel
/// read_file batch, a fetched page) are usually the very mass that
/// overflowed, so leaving the last four verbatim made the compacted
/// retry overflow again (benchmark rerun 2026-11-16, S2-7F). Bounded
/// no-op when there is nothing to compress.
pub fn compact_history(history: &mut Vec<Value>) {
    const COMPACT_MIDDLE_CAP: usize = 600;
    const COMPACT_TAIL_CAP: usize = 800;
    let n = history.len();
    if n <= 2 {
        return;
    }
    for i in 2..n {
        /* the last four messages hold the round actually in flight —
         * keep more of them than the middle, but never all of it */
        let cap = if n - i > 4 {
            COMPACT_MIDDLE_CAP
        } else {
            COMPACT_TAIL_CAP
        };
        if let Some(content) = history[i].get("content").and_then(Value::as_str) {
            let shrunk = crate::tools::truncate_chars(content, cap);
            history[i]["content"] = json!(shrunk);
        }
    }
}

/// One streamed round with protocol hold-back: a fresh StreamFilter,
/// tokens forwarded to the sink, and the `finish()` tail flushed after
/// the stream ends (the closure-borrow scope trick: `on_tok` lives in
/// an inner block so `filter` and `sink` are free again for the tail).
/// Returns the raw text plus the server-reported stop reason, and
/// whether the sink cut the stream (barge-in, or a cut tail).
fn run_stream_round(
    msgs: &[Value],
    max_tokens: i64,
    grammar: Option<&str>,
    sink: &mut StreamSink,
    held: &mut String,
) -> (
    Result<(String, Option<String>), Box<dyn std::error::Error>>,
    bool,
) {
    buffered_stream_round(sink, held, |mut on_token| {
        // First-token latency is terminal-only bookkeeping.
        chat_stream(msgs, max_tokens, &mut on_token, grammar)
            .map(|(raw, _first_ms, stop)| (raw, stop))
    })
}

/// Stream transport is injected here so hold-back and barge-in can be
/// tested without a model server or any tool execution.
fn buffered_stream_round(
    sink: &mut StreamSink,
    held: &mut String,
    generate: impl FnOnce(
        &mut dyn FnMut(&str) -> bool,
    ) -> Result<(String, Option<String>), Box<dyn std::error::Error>>,
) -> (
    Result<(String, Option<String>), Box<dyn std::error::Error>>,
    bool,
) {
    let mut filter = toolparse::StreamFilter::new();
    let mut cut = false;
    let result = {
        let mut on_tok = |tok: &str| -> bool {
            let released = filter.feed(tok);
            // Any round can end in a tool call, even an informational or
            // post-tool round. Keep its preamble private until classification.
            held.push_str(&released);
            // Poll cancellation even while no prose has been released.
            if (sink.on_released)("") {
                true
            } else {
                cut = true;
                false
            }
        };
        generate(&mut on_tok)
    };
    if !cut && result.is_ok() {
        held.push_str(&filter.finish());
    }
    (result, cut)
}

/// Surface callbacks for [`agent_turn`].
pub struct StreamSink<'a> {
    /// Receives only released text (never a tool envelope, think span, or
    /// terminal marker). Empty calls poll cancellation while prose is held;
    /// the checked final prose is released as one chunk. Return `false` to
    /// cut the stream (barge-in).
    pub on_released: &'a mut dyn FnMut(&str) -> bool,
    /// Called before a tool round's calls execute, with the tool names.
    pub on_tool_round: &'a mut dyn FnMut(&[String]),
}

/// How an agent turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentTurnEnd {
    /// A plain (tool-free) final reply completed the turn.
    Final,
    /// Barge-in cut the stream.
    Cut,
    /// The task's tool-round budget ran out while the model kept
    /// calling tools; carries the rounds that ran.
    Exhausted { rounds: usize },
}

/// Persist only a final reply the surface accepted. In particular, a
/// barge-in between the last token poll and final release must not leave
/// an unseen confirmation plan or completion claim in conversation history.
fn release_final_reply(
    history: &mut Vec<Value>,
    sink: &mut StreamSink,
    reply: &str,
    end: AgentTurnEnd,
) -> AgentTurnEnd {
    if !reply.is_empty() && !(sink.on_released)(reply) {
        return AgentTurnEnd::Cut;
    }
    let stored = toolparse::strip_trailing_terminal_markers(reply);
    if !stored.is_empty() {
        history.push(json!({"role": "assistant", "content": stored}));
    }
    end
}

/// One agent turn on `history` (which already holds the system seed and
/// the user message): stream a reply with protocol hold-back, parse it,
/// execute any tool calls against the registry, feed the results back as
/// a user message, and repeat â€” until a plain final reply, a barge-in, or
/// the iteration budget. Durable history grows with assistant envelopes
/// and result messages. Workflow guidance is added only to request copies;
/// the system seed remains stable across voice turns.
pub fn agent_turn(
    history: &mut Vec<Value>,
    max_tokens: i64,
    sink: &mut StreamSink,
) -> Result<AgentTurnEnd, Box<dyn std::error::Error>> {
    /* One turn per utterance (the voice loop and the CLI chat both come
     * through here): gated tools need a pending armed in a strictly
     * earlier turn, so a same-turn re-call can never bypass the
     * confirmation (v2.5). */
    crate::gating::begin_turn();
    let registry = tools::registry();
    /* The prompt, retry grammar and dispatcher must agree on this turn's
     * available tools. Specs are selected below from the complete utterance. */
    /* true from the round after a malformed verdict until a good round */
    let mut constrained = false;
    /* Cross-round loop guard: a model that re-emits the SAME call in a
     * later round used to re-execute it (9x web_search measured 2026-11-22).
     * Remember each (name, canonical args) -> original result for this
     * turn; repeats get the original result back with a note, cost no
     * tool execution and nudge the model to finish. Per-turn only, so
     * gated tools' two-step confirm in a later turn still works. */
    let mut seen_outputs: std::collections::HashMap<(String, String), ToolOutcome> =
        std::collections::HashMap::new();
    let timed = std::env::var_os("MOON_TIMING").is_some();
    let mut state = AgentLoopState::new();
    /* Task-class budget (plan P3 item 9): the newest user utterance
     * classifies the turn, and the class shapes the caps plus the
     * delivery-deadline notices. The default (Simple) equals the
     * historical constants, so unclassified-shape turns behave exactly
     * as measured by the benchmark suite. */
    let user_text = history
        .iter()
        .rev()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        .and_then(|m| m.get("content").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    state.budget = crate::budget::budget_for(crate::budget::classify(&user_text));
    let specs = turn_tool_specs(registry.specs(), &user_text);
    let grammar = crate::toolgrammar::tool_calls_grammar(&specs);
    let known: std::collections::HashSet<String> = specs.into_iter().map(|s| s.name).collect();
    while state.next_round() {
        /* delivery-deadline notices (plan P3 item 9): their own user
         * message at round start, so the round's prompt ends with the
         * deadline and the model delivers instead of investigating to
         * the wall (the S3-11C/S3-13C/S5-20C failure shape) */
        if let Some(notice) = state.round_start_notice() {
            history.push(json!({"role": "user", "content": notice}));
        }
        let grammar_ref: Option<&str> = if constrained {
            grammar.as_deref()
        } else {
            None
        };
        let t_llm = Instant::now();
        /* Bounded recovery ladder (plan P1): one compaction retry for a
         * context overflow, one re-spawn retry for a transport error,
         * both retrying the SAME round on fresh state. Never a
         * slow-stream restart — a still-generating stream must not be
         * replayed from scratch. */
        let mut compacted = false;
        let mut reconnected = false;
        // Hold every round, including retries and post-tool rounds: only
        // a checked, tool-free answer may reach the screen or voice.
        let mut held = String::new();
        let outcome = loop {
            let msgs = turn_messages(history, &user_text);
            held.clear();
            let attempt = run_stream_round(&msgs, max_tokens, grammar_ref, sink, &mut held);
            let retry = match &attempt.0 {
                Err(e) => {
                    let msg = e.to_string();
                    if is_context_overflow(&msg) && !compacted {
                        compacted = true;
                        RoundRetry::Compact
                    } else if is_transport_error(&msg) && !reconnected {
                        reconnected = true;
                        RoundRetry::Reconnect
                    } else {
                        RoundRetry::None
                    }
                }
                Ok(_) => RoundRetry::None,
            };
            match retry {
                RoundRetry::Compact => {
                    if timed {
                        eprintln!(
                            "[timing] round {} context overflow — compacting history, retrying",
                            state.rounds
                        );
                    }
                    compact_history(history);
                }
                RoundRetry::Reconnect => {
                    if timed {
                        eprintln!(
                            "[timing] round {} transport error — re-spawning server, retrying",
                            state.rounds
                        );
                    }
                    let _ = ensure_server(false);
                }
                RoundRetry::None => break attempt,
            }
        };
        let (raw, stop) = outcome.0?;
        let cut = outcome.1;
        if timed {
            eprintln!(
                "[timing] round {} llm {}ms",
                state.rounds,
                t_llm.elapsed().as_millis()
            );
        }
        if std::env::var_os("MOON_DEBUG_RAW").is_some() {
            /* angle brackets escaped so the dump can be read safely in
             * logs/terminals where tag-like text is a parsing hazard */
            let escaped = raw.replace('\u{3c}', "\\x3c");
            eprintln!("[debug] round {} raw: {escaped}", state.rounds);
        }
        if cut {
            // No prose or calls were released. Do not teach a later turn
            // that an interrupted, unexecuted action actually happened.
            return Ok(AgentTurnEnd::Cut);
        }

        let (_cleaned, calls) = toolparse::parse_tool_calls(&raw);
        if calls.is_empty() {
            if let Some(corrective) = state.malformed_verdict(&raw, &calls) {
                /* the NEXT round samples under the tool-call grammar so
                 * malformed syntax cannot repeat (v3) */
                constrained = true;
                history.push(json!({"role": "assistant", "content": raw}));
                history.push(json!({"role": "user", "content": corrective}));
                continue;
            }
            if let Some(corrective) = state.dsml_drift_verdict(&raw) {
                /* first-contact DSML drift: grammar-force the retry so
                 * the native envelope spelling becomes unrepresentable */
                constrained = true;
                history.push(json!({"role": "assistant", "content": raw}));
                history.push(json!({"role": "user", "content": corrective}));
                continue;
            }
            if let Some(corrective) = state.action_verdict(&user_text, &held) {
                /* action asked, nothing called: the held narration is
                 * dropped and not kept in history (it would teach the model
                 * that narrating is acceptable), only the nudge. The retry
                 * stays UNconstrained on purpose: a request no tool serves
                 * must be able to end in an honest "I can't do that", not a
                 * forced wrong-tool call. */
                constrained = false;
                history.push(json!({"role": "user", "content": corrective}));
                continue;
            }
            if state.unsupported_completion(&held) {
                // The bounded retry also narrated success. Do not leak or
                // store it as fact; finish with an honest deterministic reply.
                let reply = state.unverified_reply();
                return Ok(release_final_reply(
                    history,
                    sink,
                    reply,
                    AgentTurnEnd::Final,
                ));
            }
            if let Some(corrective) = state.truncation_verdict(stop.as_deref()) {
                /* token-cap fragment (plan P1): a mid-sentence reply is
                 * not an answer — one corrective continuation, checked
                 * after the malformed/DSML verdicts */
                history.push(json!({"role": "assistant", "content": raw}));
                history.push(json!({"role": "user", "content": corrective}));
                continue;
            }
            if requests_file_write(&user_text)
                && !state.wrote_file
                && !state.awaiting_confirmation
                && !is_clarification_or_limitation(&held)
            {
                held.push_str("\nThe requested file has not been saved; this task is incomplete.");
            }
            return Ok(release_final_reply(
                history,
                sink,
                &held,
                AgentTurnEnd::Final,
            ));
        }

        /* An envelope that parses but names NO registered tool is protocol
         * drift (LFM3's `tool_name` placeholder measured 2026-11-22), not
         * work. Dispatching it burns a round on an "unknown tool" result.
         * Grammar-force a clean retry instead. Gated tools and real calls
         * are unaffected. */
        let registered: Vec<_> = calls
            .into_iter()
            .filter(|c| known.contains(&c.name))
            .collect();
        if registered.is_empty() {
            constrained = true;
            history.push(json!({"role": "assistant", "content": raw}));
            history.push(json!({"role": "user", "content": "That tool name is not in the available tools. Emit a valid tool call using exactly one of the listed tool names and the documented envelope format."}));
            continue;
        }
        // De-duplicate repeated identical calls before dispatch: a
        // degenerate reply can loop its envelope several times.
        let calls = dedup_tool_calls(registered);
        state.retries = 0;

        let stored = toolparse::strip_trailing_terminal_markers(&raw);
        history.push(json!({"role": "assistant", "content": stored}));
        let names: Vec<String> = calls.iter().map(|c| c.name.clone()).collect();
        (sink.on_tool_round)(&names);
        /* one call takes the plain path; several calls execute together
         * on parallel workers (v3, bounded to 4 at a time) with results
         * in call order */
        let t_tools = Instant::now();
        /* Task-class budget (plan P3 item 9): every call is decided
         * before dispatch. Spent web/tool-call budgets and tools blocked
         * for definitive unsupported-capability errors get a
         * deterministic refusal tool_result without running; allowed
         * calls dispatch exactly as before (one on the plain path,
         * several on parallel workers), results stay in call order. */
        let mut slots: Vec<Option<ToolOutcome>> = Vec::with_capacity(calls.len());
        let mut runnable: Vec<(usize, &toolparse::ParsedToolCall, (String, String))> = Vec::new();
        let mut repeats = 0usize;
        for (i, call) in calls.iter().enumerate() {
            if let Some(error) = file_destination_error(&user_text, call) {
                slots.push(Some(ToolOutcome {
                    name: call.name.clone(),
                    status: "error".into(),
                    output: error,
                    phase: crate::tools::DispatchPhase::Invalid,
                }));
                continue;
            }
            let sig = call_signature(call);
            if let Some(previous) = seen_outputs.get(&sig) {
                /* Same call was already executed earlier THIS turn. Feed
                 * back the original result instead of running it again:
                 * kills the 9x web_search loop without losing information. */
                slots.push(Some(repeated_outcome(previous)));
                repeats += 1;
                continue;
            }
            match state.decide_call(&call.name) {
                Ok(()) => {
                    slots.push(None);
                    runnable.push((i, call, sig));
                }
                Err(refusal) => slots.push(Some(ToolOutcome {
                    name: call.name.clone(),
                    status: "error".to_string(),
                    output: refusal,
                    phase: crate::tools::DispatchPhase::Invalid,
                })),
            }
        }
        if runnable.len() == 1 {
            let (i, call, sig) = &runnable[0];
            if std::env::var("MOON_TRACE_TOOLS").is_ok() {
                eprintln!("TRACE call {} args={}", call.name, call.arguments);
            }
            let (result, phase) = registry.dispatch_classified(&call.name, &call.arguments);
            let (status, output) = match result {
                Ok(out) => ("ok", out),
                Err(e) => ("error", e),
            };
            let outcome = ToolOutcome {
                name: call.name.clone(),
                status: status.to_string(),
                output,
                phase,
            };
            seen_outputs.insert(sig.clone(), outcome.clone());
            slots[*i] = Some(outcome);
        } else if runnable.len() > 1 {
            let batch: Vec<(String, Value)> = runnable
                .iter()
                .map(|(_, c, _)| (c.name.clone(), c.arguments.clone()))
                .collect();
            let results = registry.dispatch_batch(&batch);
            for ((i, _, sig), o) in runnable.iter().zip(results) {
                let (status, output) = match o.result {
                    Ok(out) => ("ok", out),
                    Err(e) => ("error", e),
                };
                let outcome = ToolOutcome {
                    name: o.name,
                    status: status.to_string(),
                    output,
                    phase: o.phase,
                };
                seen_outputs.insert(sig.clone(), outcome.clone());
                slots[*i] = Some(outcome);
            }
        }
        let outcomes: Vec<ToolOutcome> = slots.into_iter().flatten().collect();
        state.record_outcomes(&outcomes);
        if timed {
            eprintln!(
                "[timing] round {} tools {}ms over {} call(s){}{}",
                state.rounds,
                t_tools.elapsed().as_millis(),
                runnable.len(),
                if runnable.len() > 1 { " parallel" } else { "" },
                if repeats > 0 {
                    format!(" ({} repeat(s) skipped)", repeats)
                } else {
                    String::new()
                },
            );
        }
        /* the results message, plus the escalation-ladder verdict (v3
         * hardening) which may append a corrective note or force the
         * next round to sample under the tool-call grammar */
        let mut results_msg = tool_results_user_message(&outcomes);
        if repeats > 0 {
            results_msg.push_str(
                "\nNote: repeated tool calls were not re-executed - the earlier results above are still current. Complete any remaining steps or report limitations.",
            );
        }
        /* definitive unsupported-capability results (plan P3 item 9):
         * block the tool for the rest of the turn and tell the model
         * once, so it never spends rounds re-calling a missing
         * capability */
        if let Some(note) = state.unsupported_verdict(&outcomes) {
            results_msg.push('\n');
            results_msg.push_str(&note);
        }
        match state.validation_verdict(&outcomes) {
            ValidationStep::None => constrained = false,
            ValidationStep::Corrective(note) => {
                results_msg.push('\n');
                results_msg.push_str(&note);
                constrained = false;
            }
            ValidationStep::ForceGrammar => constrained = true,
        }
        history.push(json!({
            "role": "user",
            "content": results_msg
        }));
    }
    let reply = "I couldn't complete all the requested steps within the tool limit. Please check the partial results; I can't report the task as finished.";
    Ok(release_final_reply(
        history,
        sink,
        reply,
        AgentTurnEnd::Exhausted {
            rounds: state.rounds,
        },
    ))
}

/* ================================================================ */
/* server lifecycle                                                 */
/* ================================================================ */

/// Shared HTTP agent. Global budget is generous because a completion can
/// legitimately run for tens of seconds on CPU.
static AGENT: OnceLock<ureq::Agent> = OnceLock::new();

fn agent() -> &'static ureq::Agent {
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(300)))
            /* Non-200s must reach chat_stream/complete's own status
             * checks, which format "llama-server error {status}: {body}"
             * — ureq's default Err(Error::StatusCode(n)) hides the body
             * and dodges the recovery ladder's overflow matcher
             * (benchmark 2026-11-16 rerun, S2-7A/S4-15A). */
            .http_status_as_error(false)
            .build()
            .into()
    })
}

fn base_url() -> String {
    format!("http://127.0.0.1:{PORT}")
}

/// True when a llama-server is up and has finished loading the model.
fn server_ready() -> bool {
    matches!(
        agent()
            .get(&format!("{}/health", base_url()))
            .config()
            .timeout_global(Some(Duration::from_secs(2)))
            .build()
            .call(),
        Ok(resp) if resp.status().as_u16() == 200,
    )
}

/// Human-readable name of the active LLM, for CLI/voice banners.
pub fn model_label() -> &'static str {
    profile().label
}

/// Lowercased file name of the GGUF the active profile expects to serve,
/// e.g. "lfm3-omni-2b-q4_k_m.gguf" or "qwen3-5-4b-q4_k_m.gguf" — the
/// identity a reused server must carry.
fn expected_model_id() -> &'static str {
    static EXPECTED: OnceLock<String> = OnceLock::new();
    EXPECTED.get_or_init(|| model_id_from_gguf(profile().gguf))
}

/// Pure form of the identity derivation, so tests can pin every
/// profile's expected id without touching process-wide env state.
fn model_id_from_gguf(gguf: &str) -> String {
    std::path::Path::new(gguf)
        .file_name()
        .map(|f| f.to_string_lossy().to_lowercase())
        .unwrap_or_else(|| gguf.to_lowercase())
}

/// Extract the GGUF file name from a llama-server /props body. Tolerant
/// across builds: the live bundled build (b12359) reports `model_path`
/// top-level; `model_alias` is the older spelling. None when the body is
/// not props-shaped JSON (a foreign server, a 404 page).
fn parse_props_model_id(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    for key in ["model_path", "model_alias"] {
        if let Some(p) = v.get(key).and_then(|x| x.as_str()) {
            if let Some(name) = std::path::Path::new(p).file_name() {
                return Some(name.to_string_lossy().to_lowercase());
            }
        }
    }
    None
}

/// The running server's own model identity (GGUF file name, lowercased)
/// from its /props endpoint; None when it does not answer with one
/// (foreign server on the port, or a llama-server build without /props).
fn server_model_id() -> Option<String> {
    let mut resp = agent()
        .get(&format!("{}/props", base_url()))
        .config()
        .timeout_global(Some(Duration::from_secs(2)))
        .build()
        .call()
        .ok()?;
    resp.body_mut()
        .read_to_string()
        .ok()
        .and_then(|b| parse_props_model_id(&b))
}

/// Which llama.cpp build to try. The GPU build is preferred; the CPU
/// build runs on any Windows x64 machine.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Backend {
    Gpu,
    Cpu,
}

impl Backend {
    fn exe(self) -> std::path::PathBuf {
        match self {
            Backend::Gpu => paths::asset(LLAMA_GPU_EXE),
            Backend::Cpu => paths::asset(LLAMA_CPU_EXE),
        }
    }
    fn label(self) -> &'static str {
        match self {
            Backend::Gpu => "gpu",
            Backend::Cpu => "cpu",
        }
    }
    /* Generous on purpose: a slow-but-working load must never be killed.
     * Real failures (no driver, no VRAM, crash) surface as a fast-fail
     * hint or an early process exit, not as a timeout. Measured here:
     * gpu 17 s with a cold disk cache, cpu 4 s. */
    fn startup_timeout(self) -> Duration {
        match self {
            Backend::Gpu => Duration::from_secs(90),
            Backend::Cpu => Duration::from_secs(150),
        }
    }
}

/* Lowercase fragments of llama-server stderr that mean "this machine
 * cannot run the Vulkan build"; each one triggers an immediate fallback
 * to the CPU build instead of waiting out the timeout. */
const GPU_FAIL_HINTS: [&str; 5] = [
    "0 vulkan devices",
    "failed to create vulkan",
    "vkcreateinstance",
    "out_of_device_memory",
    "device lost",
];

/// Records the backend preference from the first ensure_server call so
/// later calls (prefill pings during a running session) reuse the same
/// choice instead of re-deriving it.
static FORCE_CPU: OnceLock<bool> = OnceLock::new();

/// Start a llama-server (GPU build first, CPU build as the automatic
/// fallback) unless one is already serving, then wait until the model is
/// fully loaded (health endpoint returns 200). `force_cpu` skips the
/// GPU attempt entirely.
pub fn ensure_server(force_cpu: bool) -> Result<(), Box<dyn std::error::Error>> {
    let force_cpu = *FORCE_CPU.get_or_init(|| force_cpu || std::env::var("MOON_LLM_CPU").is_ok());
    if server_ready() {
        /* BUG-006: /health says "a llama-server is up", not "the RIGHT
         * model is up" â€” a wrong-model or foreign server on the port
         * used to be reused blindly (degraded answers, no error).
         * Identify it via /props before reusing; refuse loudly on
         * mismatch. Fail-closed when /props carries no identity. */
        match server_model_id() {
            Some(id) if id == expected_model_id() => {
                println!("  llm       : reusing already-running llama-server (:{PORT})");
                return Ok(());
            }
            Some(id) => {
                let msg = format!(
                    "port {PORT} is already serving a DIFFERENT model ('{id}', expected \
                     '{}'). Kill that llama-server, then run IGRIS again.",
                    expected_model_id()
                );
                eprintln!("  llm       : {msg}");
                return Err(msg.into());
            }
            None => {
                let msg = format!(
                    "port {PORT} answers /health but is not our llama-server (/props \
                     carries no model identity). Free the port, then run IGRIS again."
                );
                eprintln!("  llm       : {msg}");
                return Err(msg.into());
            }
        }
    }
    let order: &[Backend] = if force_cpu {
        &[Backend::Cpu]
    } else {
        &[Backend::Gpu, Backend::Cpu]
    };
    let mut last_err = String::new();
    for (attempt, &backend) in order.iter().enumerate() {
        match try_start(backend) {
            Ok(device) => {
                let dev = device.map(|d| format!(" ({d})")).unwrap_or_default();
                println!(
                    "  llm       : llama.cpp {} backend ready{}",
                    backend.label(),
                    dev
                );
                return Ok(());
            }
            Err(reason) => {
                eprintln!("  llm       : {} build failed: {reason}", backend.label());
                last_err = reason;
                if attempt + 1 < order.len() {
                    eprintln!("  llm       : falling back to the cpu build");
                }
            }
        }
    }
    Err(format!("no llama-server could be started: {last_err}").into())
}

/* ================================================================ */
/* isolated spawn (BUG-010): the server must inherit NOTHING         */
/* ================================================================ */

/// BUG-010: a llama-server spawned through `std::process::Command`
/// inherits *every* inheritable handle this process holds â€” std always
/// calls CreateProcessW with `bInheritHandles=TRUE` and never builds a
/// `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`. When we run under a redirected
/// `cargo run` (or any pipeline), our handle table carries the parent
/// chain's pipe write-ends twice: cargo's original handle plus std's
/// inheritable duplicate made for us. Clearing the inherit flag on our
/// three GetStdHandle entries cannot reach the originals, so the
/// immortal detached server kept the pipe write-ends alive and outer
/// pipelines never saw EOF even after this process had exited (the
/// app-level trace always ran to completion). This manual spawn passes
/// an explicit handle list instead: the child receives exactly its
/// three std handles and nothing else, no matter what we happen to
/// hold. Closing our process handle never kills the child â€” the server
/// outlives this process by design.
pub(crate) struct IsolatedChild {
    process: windows::Win32::Foundation::HANDLE,
    pid: u32,
}

// The owned HANDLE is an opaque process handle: moving it between threads
// is safe, and BrowserSession keeps it behind a Mutex (one caller at a time).
unsafe impl Send for IsolatedChild {}
unsafe impl Sync for IsolatedChild {}

impl IsolatedChild {
    pub(crate) fn pid(&self) -> u32 {
        self.pid
    }

    /// Has the child exited? Non-blocking.
    pub(crate) fn try_wait(&self) -> bool {
        use windows::Win32::Foundation::WAIT_OBJECT_0;
        use windows::Win32::System::Threading::WaitForSingleObject;
        unsafe { WaitForSingleObject(self.process, 0) == WAIT_OBJECT_0 }
    }

    /// Terminate the child (startup-failure paths) and reap it briefly.
    pub(crate) fn kill(&self) {
        use windows::Win32::System::Threading::{TerminateProcess, WaitForSingleObject};
        unsafe {
            let _ = TerminateProcess(self.process, 1);
            let _ = WaitForSingleObject(self.process, 2000);
        }
    }
}

impl Drop for IsolatedChild {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.process);
        }
    }
}

/// Spawn a detached process with the same isolated handle table used for
/// llama-server. Other tools (notably `open_url` launching Chrome) used
/// plain `std::process::Command`, which sets bInheritHandles=TRUE without a
/// handle list: a browser spawned under a redirected shell then kept the
/// parent's pipe write-ends alive after the app exited, so the caller hung
/// for minutes waiting for EOF (measured 392 s on the example.com probe).
/// Dropping the returned child closes only our handle - the process lives.
pub(crate) fn spawn_detached(
    exe: &std::path::Path,
    args: &[String],
    stderr_log: &std::path::Path,
) -> Result<(), String> {
    spawn_isolated(exe, args, stderr_log).map(|_| ())
}

/// Spawn `exe` with `args`, stdio = NUL / NUL / `stderr_log`, inheriting
/// no handle beyond those three (see [`IsolatedChild`]).
pub(crate) fn spawn_isolated(
    exe: &std::path::Path,
    args: &[String],
    stderr_log: &std::path::Path,
) -> Result<IsolatedChild, String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::{
        CloseHandle, GENERIC_ACCESS_RIGHTS, GENERIC_READ, GENERIC_WRITE, HANDLE,
        HANDLE_FLAG_INHERIT, SetHandleInformation,
    };
    use windows::Win32::Storage::FileSystem::{
        CREATE_ALWAYS, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE,
        OPEN_EXISTING,
    };
    use windows::Win32::System::Threading::{
        CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
        InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
        PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION,
        STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW, UpdateProcThreadAttribute,
    };
    use windows::core::{PCWSTR, PWSTR};

    /* Child stdio: NUL for stdin/stdout, the startup log for stderr. The
     * log is shared read+write so the poll loop in try_start can read it
     * while the server writes. */
    let nul = |access: GENERIC_ACCESS_RIGHTS| -> Result<HANDLE, String> {
        let mut w: Vec<u16> = "\\\\.\\NUL".encode_utf16().collect();
        w.push(0);
        unsafe {
            CreateFileW(
                PCWSTR(w.as_mut_ptr()),
                access.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
            .map_err(|e| format!("opening NUL failed: {e}"))
        }
    };
    let h_in = nul(GENERIC_READ)?;
    let h_out = nul(GENERIC_WRITE)?;
    let mut path_w: Vec<u16> = stderr_log.as_os_str().encode_wide().collect();
    path_w.push(0);
    let h_err = unsafe {
        CreateFileW(
            PCWSTR(path_w.as_mut_ptr()),
            GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            CREATE_ALWAYS,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
        .map_err(|e| format!("opening server stderr log failed: {e}"))
    }?;

    /* All three handles must be inheritable to travel through the handle
     * list. */
    for h in [h_in, h_out, h_err] {
        unsafe {
            SetHandleInformation(h, HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT)
                .map_err(|e| format!("SetHandleInformation failed: {e}"))?;
        }
    }

    /* One-entry attribute list restricting inherited handles to exactly
     * [stdin, stdout, stderr]. The handle array MUST stay alive until
     * CreateProcessW returns below: Windows reads the list during process
     * creation (dropping it here yields ERROR_INVALID_PARAMETER 0x80070057
     * at spawn time, intermittently per backend). */
    let handles = [h_in, h_out, h_err];
    let mut size = 0usize;
    unsafe {
        /* Probe call: it "fails" by design and leaves the required
         * buffer size in `size`. */
        let _ = InitializeProcThreadAttributeList(None, 1, None, &mut size);
    }
    let mut list_buf = vec![0u8; size];
    let list = LPPROC_THREAD_ATTRIBUTE_LIST(list_buf.as_mut_ptr().cast());
    unsafe {
        InitializeProcThreadAttributeList(Some(list), 1, None, &mut size)
            .map_err(|e| format!("InitializeProcThreadAttributeList failed: {e}"))?;
        UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            Some(handles.as_ptr().cast()),
            core::mem::size_of::<[HANDLE; 3]>(),
            None,
            None,
        )
        .map_err(|e| format!("UpdateProcThreadAttribute failed: {e}"))?;
    }

    let mut si = STARTUPINFOEXW::default();
    si.StartupInfo.cb = core::mem::size_of::<STARTUPINFOEXW>() as u32;
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.StartupInfo.hStdInput = h_in;
    si.StartupInfo.hStdOutput = h_out;
    si.StartupInfo.hStdError = h_err;
    si.lpAttributeList = list;

    let mut cmdline = make_command_line(exe, args);
    let mut exe_wide: Vec<u16> = exe.as_os_str().encode_wide().collect();
    exe_wide.push(0);
    let mut pi: PROCESS_INFORMATION = unsafe { core::mem::zeroed() };
    let spawn = unsafe {
        CreateProcessW(
            PCWSTR(exe_wide.as_mut_ptr()),
            Some(PWSTR(cmdline.as_mut_ptr())),
            None,
            None,
            true, /* bInheritHandles â€” the attribute list is what restricts */
            /* EXTENDED_STARTUPINFO_PRESENT is mandatory with a
             * STARTUPINFOEXW: without it CreateProcessW reads the struct
             * as a plain STARTUPINFOW and silently ignores the attribute
             * list (first live run leaked every handle again). */
            PROCESS_CREATION_FLAGS(EXTENDED_STARTUPINFO_PRESENT.0),
            None, /* environment: inherit ours */
            PCWSTR::null(),
            &si as *const STARTUPINFOEXW as *const STARTUPINFOW,
            &mut pi,
        )
        .map_err(|e| format!("CreateProcessW failed: {e}"))
    };
    /* The list and the child-side std handles were consumed by
     * CreateProcessW â€” drop our copies, list first. */
    unsafe {
        DeleteProcThreadAttributeList(list);
        let _ = CloseHandle(h_in);
        let _ = CloseHandle(h_out);
        let _ = CloseHandle(h_err);
    }
    spawn?;
    unsafe {
        let _ = CloseHandle(pi.hThread);
    }
    Ok(IsolatedChild {
        process: pi.hProcess,
        pid: pi.dwProcessId,
    })
}

/// Compose a Windows command line with the same quoting rules
/// std::process::Command uses (MSVCRT parsing: double every backslash
/// that precedes a quote, 2n+1 backslashes to emit a quote, double
/// trailing backslashes before a closing quote).
fn make_command_line(exe: &std::path::Path, args: &[String]) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let mut cmd = Vec::new();
    append_arg(&exe.as_os_str().encode_wide().collect::<Vec<_>>(), &mut cmd);
    for a in args {
        cmd.push(b' ' as u16);
        append_arg(&a.encode_utf16().collect::<Vec<_>>(), &mut cmd);
    }
    cmd.push(0);
    cmd
}

fn append_arg(arg: &[u16], cmd: &mut Vec<u16>) {
    let quote = arg.is_empty()
        || arg
            .iter()
            .any(|&c| c == b' ' as u16 || c == b'\t' as u16 || c == b'"' as u16);
    if quote {
        cmd.push(b'"' as u16);
    }
    let mut bs = 0usize;
    for &c in arg {
        if c == b'\\' as u16 {
            bs += 1;
        } else if c == b'"' as u16 {
            for _ in 0..2 * bs + 1 {
                cmd.push(b'\\' as u16);
            }
            cmd.push(b'"' as u16);
            bs = 0;
        } else {
            for _ in 0..bs {
                cmd.push(b'\\' as u16);
            }
            cmd.push(c);
            bs = 0;
        }
    }
    if quote {
        for _ in 0..2 * bs {
            cmd.push(b'\\' as u16);
        }
        cmd.push(b'"' as u16);
    }
}

/// Spawn one backend and poll it until healthy. Ok carries the GPU device
/// name when one shows up in the startup log. The child is deliberately
/// not killed on success: it outlives this process and keeps serving for
/// later runs of the app.
fn try_start(backend: Backend) -> Result<Option<String>, String> {
    let exe = backend.exe();
    if !exe.exists() {
        return Err(format!(
            "{} not found (provision the assets tree, see README)",
            exe.display()
        ));
    }
    let prof = profile();
    let mut args = vec![
        "-m".into(),
        paths::asset(prof.gguf).to_string_lossy().into_owned(),
        "-c".into(),
        CTX_TOKENS.to_string(),
        "-fa".into(),
        "on".into(), /* flash attention: ~2x decode speed on this GPU */
        /* KV-shifting chunk reuse: a new request may also reuse interior
         * cache chunks, not just the leading prefix. */
        "--cache-reuse".into(),
        "1".into(),
        /* Do not pass -np: an explicit slot count disables the unified KV
         * buffer and cache-reuse gets rejected. Default slots (4 here) are
         * picked per request by LCP similarity, which keeps the warm slot
         * in play. */
        "--no-webui".into(), /* terminal-only use; the port stays API-exclusive */
        "--port".into(),
        PORT.to_string(),
    ];
    if prof.swa_full {
        /* LFM3 mixes sliding-window attention layers; the default SWA
         * cache rejects KV-shift reuse ("cache_reuse is not supported by
         * this context"). --swa-full stores the full window and unlocks
         * prompt-prefix reuse. Qwen3.5 has no SWA layers, so skip it. */
        args.push("--swa-full".into());
    }
    if backend == Backend::Gpu {
        args.push("-ngl".into());
        args.push("99".into()); /* offload every layer (Vulkan) */
    }
    /* The server's stderr (startup log; the Vulkan build's failure
     * reasons only appear there) is captured to a file that the poll
     * loop below re-reads â€” no pipe, no reader thread, nothing that
     * could block the server or leak into it. */
    let stderr_log = std::env::temp_dir().join("igris-llama-server-stderr.log");
    let child =
        spawn_isolated(&exe, &args, &stderr_log).map_err(|e| format!("spawn failed: {e}"))?;

    /* Startup-log state: lines seen so far, and the first GPU failure
     * hint (no device, no VRAM) that triggers the CPU fallback
     * immediately instead of waiting out the timeout. */
    let mut lines: Vec<String> = Vec::new();
    let mut fail_reason: Option<String> = None;
    let is_gpu = backend == Backend::Gpu;
    let started = Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(&stderr_log) {
            let fresh: Vec<String> = text.lines().map(str::to_string).collect();
            if is_gpu && fail_reason.is_none() {
                for line in &fresh {
                    let low = line.to_lowercase();
                    if GPU_FAIL_HINTS.iter().any(|h| low.contains(h)) {
                        fail_reason = Some(line.clone());
                        break;
                    }
                }
            }
            lines = fresh;
        }
        if let Some(reason) = fail_reason.clone() {
            child.kill();
            return Err(reason);
        }
        if child.try_wait() {
            let reason = lines
                .last()
                .cloned()
                .unwrap_or_else(|| "no stderr output".into());
            return Err(format!("exited before becoming healthy: {reason}"));
        }
        if server_ready() {
            return Ok(device_name(&lines));
        }
        if started.elapsed() > backend.startup_timeout() {
            child.kill();
            return Err(format!(
                "{} did not become healthy in time",
                backend.exe().display()
            ));
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// Best-effort GPU name from the startup log, e.g. a line like
/// "ggml_vulkan: 0 = NVIDIA GeForce MX350 (NVIDIA) | ..." yields
/// "NVIDIA GeForce MX350".
fn device_name(lines: &[String]) -> Option<String> {
    lines.iter().find_map(|line| {
        let rest = line.trim().strip_prefix("ggml_vulkan:")?;
        let idx = rest.find(" = ")?;
        let after = &rest[idx + 3..];
        let end = after.find(" (").unwrap_or(after.len());
        let name = after[..end].trim();
        (!name.is_empty()).then(|| name.to_string())
    })
}

/* ================================================================ */
/* raw completions API                                              */
/* ================================================================ */

/* POST the prompt and return the parsed JSON envelope. */
fn complete(body: Value) -> Result<Value, Box<dyn std::error::Error>> {
    let mut resp = agent()
        .post(&format!("{}/v1/completions", base_url()))
        .header("Content-Type", "application/json")
        .send_json(&body)?;
    if resp.status().as_u16() != 200 {
        let status = resp.status();
        let mut raw = Vec::new();
        let _ = resp.into_body().into_reader().read_to_end(&mut raw);
        return Err(format!(
            "llama-server error {status}: {}",
            String::from_utf8_lossy(&raw)
        )
        .into());
    }
    let raw = resp.body_mut().read_to_string()?;
    Ok(serde_json::from_str(&raw)?)
}

/// Warm the server's prompt cache with text the user has spoken so far.
///
/// This is the heart of "live context": while the user is still talking,
/// the partial transcript is pushed to the model as a max_tokens=1
/// request over the raw completions endpoint. llama-server keeps per-slot
/// KV caches and reuses the longest common prefix of every request, and
/// because the ping prompt is rendered open-ended (no closing <|im_end|>)
/// it is a strict token-prefix of the final request, which only has to
/// process the tokens spoken since the last ping -> the answer starts
/// almost instantly.
///
/// Returns the number of prompt tokens served from cache (0 = cold start).
pub fn prefill(messages: &[Value]) -> Result<u64, Box<dyn std::error::Error>> {
    ensure_server(false)?;
    let body = json!({
        "prompt": render_prompt(messages, false, profile().style),
        "max_tokens": 1,
        "temperature": 0.0,
        "cache_prompt": true,
    });
    let v = complete(body)?;
    Ok(v["timings"]["cache_n"].as_u64().unwrap_or(0))
}

/// Streaming completion: each generated token is passed to `on_token` the
/// moment it arrives (SSE over the raw completions endpoint). The callback
/// returns false to abort the stream early (e.g. push-to-talk released
/// mid-reply); the reply so far is returned and the rest is discarded.
/// Returns the full reply text and the latency to the first token in ms.
/// The prompt is rendered closed-ended so the model answers after the
/// generation prompt; generation stops at the EOS token, so no template
/// junk reaches the caller.
///
/// `grammar` is an optional GBNF string passed to llama-server's
/// `grammar` sampling constraint (see [`crate::toolgrammar`]); callers
/// pass `None` for normal rounds and the tool-call grammar for
/// corrective retries, where the model must emit a well-formed envelope.
pub fn chat_stream(
    messages: &[Value],
    max_tokens: i64,
    on_token: &mut impl FnMut(&str) -> bool,
    grammar: Option<&str>,
) -> Result<(String, u128, Option<String>), Box<dyn std::error::Error>> {
    let t0 = Instant::now();
    let mut body = json!({
        "prompt": render_prompt(messages, true, profile().style),
        "max_tokens": max_tokens,
        "temperature": TEMPERATURE,
        "top_k": TOP_K,
        "stream": true,
        "cache_prompt": true,
    });
    /* `grammar` is llama-server's GBNF sampling constraint (native to the
     * /v1/completions endpoint, live-probed 2026-11-15). It changes only
     * the sampler, never the prompt, so the KV cache is unaffected. */
    if let Some(g) = grammar {
        body["grammar"] = json!(g);
    }
    let resp = agent()
        .post(&format!("{}/v1/completions", base_url()))
        .header("Content-Type", "application/json")
        .send_json(&body)?;
    if resp.status().as_u16() != 200 {
        let status = resp.status();
        let mut raw = Vec::new();
        let _ = resp.into_body().into_reader().read_to_end(&mut raw);
        return Err(format!(
            "llama-server error {status}: {}",
            String::from_utf8_lossy(&raw)
        )
        .into());
    }
    /* The body reader is Read but not BufRead, so SSE lines are split
     * manually from an accumulating byte buffer. Raw completions deltas
     * live in choices[0].text (the chat endpoint uses delta.content). */
    let mut reader = resp.into_body().into_reader();
    let mut out = String::new();
    let mut first_ms: Option<u128> = None;
    let mut stop: Option<String> = None;
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 8192];
    'outer: loop {
        /* handle every complete line currently in the buffer */
        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line_bytes[..line_bytes.len() - 1]);
            let t = line.trim();
            if !t.starts_with("data:") {
                continue;
            }
            let data = t["data:".len()..].trim();
            if data == "[DONE]" {
                break 'outer;
            }
            let v: Value = match serde_json::from_str(data) {
                Ok(v) => v,
                Err(_) => continue,
            };
            /* capture the terminal stop reason (both field spellings
             * exist across llama.cpp builds) so the agent loop can tell
             * a natural end from a token-cap truncation (plan P1) */
            if let Some(reason) = stop_reason_from_chunk(&v) {
                stop = Some(reason);
            }
            if let Some(tok) = v["choices"][0]["text"].as_str()
                && !tok.is_empty()
            {
                if first_ms.is_none() {
                    first_ms = Some(t0.elapsed().as_millis());
                }
                if !on_token(tok) {
                    break 'outer;
                }
                out.push_str(tok);
            }
        }
        /* refill */
        match reader.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(e) => return Err(e.into()),
        }
    }
    let first = first_ms.unwrap_or_else(|| t0.elapsed().as_millis());
    Ok((out, first, stop))
}

/// finish_reason/stop_reason from one SSE completion chunk: raw
/// /v1/completions chunks spell it `finish_reason`, some builds spell
/// `stop_reason` — capture BOTH so a token-cap cut (`"length"`) is
/// visible to the agent loop. Null/empty/absent means "no reason yet".
fn stop_reason_from_chunk(v: &Value) -> Option<String> {
    let c = &v["choices"][0];
    c["finish_reason"]
        .as_str()
        .or_else(|| c["stop_reason"].as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/* ================================================================ */
/* terminal chat                                                    */
/* ================================================================ */

/// One persona turn streamed to the terminal under the minimal `ai:-`
/// label; tokens print the moment they arrive.
fn stream_persona(
    prompt: &str,
    max_tokens: i64,
    tools_on: bool,
    skill_hint: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut history: Vec<Value> = vec![
        json!({
            "role": "system",
            "content": system_prompt_with_tools(SYSTEM_PROMPT, tools_on, skill_hint)
        }),
        json!({"role": "user", "content": prompt}),
    ];
    print!("ai:- ");
    std::io::stdout().flush()?;
    if !tools_on {
        /* escape hatch: exactly the pre-tools behavior */
        let mut on_tok = |tok: &str| -> bool {
            print!("{tok}");
            let _ = std::io::stdout().flush();
            true
        };
        chat_stream(&history, max_tokens, &mut on_tok, None)?;
        println!();
        return Ok(());
    }

    let mut on_released = |released: &str| -> bool {
        print!("{released}");
        let _ = std::io::stdout().flush();
        true
    };
    let mut on_tool_round = |names: &[String]| {
        println!("\nexecuting: {}", names.join(", "));
    };
    let mut sink = StreamSink {
        on_released: &mut on_released,
        on_tool_round: &mut on_tool_round,
    };
    let end = agent_turn(&mut history, max_tokens, &mut sink)?;
    if let AgentTurnEnd::Exhausted { rounds } = end {
        println!("\n(gave up after {rounds} tool rounds)");
    } else {
        println!();
    }
    Ok(())
}

/// `chat` subcommand: one-shot with arguments, or an interactive loop when
/// called without arguments. Replies stream token-by-token.
pub fn cmd_chat(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut force_cpu = false;
    let mut no_tools = false;
    let mut image: Option<String> = None;
    let mut rest: Vec<&str> = Vec::new();
    let mut iter = args.iter();
    while let Some(a) = iter.next() {
        match a.as_str() {
            "--cpu" => force_cpu = true,
            "--no-tools" => no_tools = true,
            "--image" => {
                image = Some(
                    iter.next()
                        .ok_or("chat --image needs a path to an image file")?
                        .clone(),
                );
            }
            _ => rest.push(a.as_str()),
        }
    }
    let tools_on = tools_enabled(no_tools);
    let question = rest.join(" ");
    /* Skill selection must see only the user's words: an image description
     * can contain 'website'/'file'/'search' and would pick a bogus skill. */
    let skill_hint = question.clone();
    let prompt = if let Some(path) = image {
        println!("  vision   : describing {path} with Mirage (first run loads the engine)...");
        let description = crate::vision::describe_image(std::path::Path::new(&path))?;
        format!("[Image analysis]\n{description}\n\nUser question: {question}")
    } else {
        question
    };
    ensure_server(force_cpu)?;

    if !prompt.is_empty() {
        return stream_persona(&prompt, 1024, tools_on, &skill_hint);
    }

    println!("Type a prompt (empty line or 'exit' to quit):");
    let stdin = std::io::stdin();
    let mut line = String::new();
    loop {
        print!("> ");
        std::io::stdout().flush()?;
        line.clear();
        stdin.lock().read_line(&mut line)?;
        let q = line.trim();
        if q.is_empty() || q.eq_ignore_ascii_case("exit") || q.eq_ignore_ascii_case("quit") {
            break;
        }
        if let Err(e) = stream_persona(q, 1024, tools_on, q) {
            println!("  error: {e}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ZeroClaw protocol block, transcribed independently through
    /// unicode escapes, pinned byte-for-byte against our runtime
    /// construction so the "verbatim port" claim stays true â€” including
    /// our two appended rules (persistent memory, v1.2; gated tools,
    /// v2.5).
    #[test]
    fn tool_call_protocol_instructions_is_upstream_verbatim() {
        let open = "\u{3c}tool_call\u{3e}";
        let close = "\u{3c}/tool_call\u{3e}";
        let result = "\u{3c}tool_result\u{3e}";
        let expected = "## Tool Use Protocol\n\n\
To use a tool, wrap a JSON object in "
            .to_string()
            + open
            + close
            + " tags:\n\n```\n"
            + open
            + "\n{\"name\": \"tool_name\", \"arguments\": {\"param\": \"value\"}}\n"
            + close
            + "\n```\n\nCRITICAL: Output actual "
            + open
            + " tags\u{2014}never describe steps or give examples.\n\n\
Example: User says something that needs a tool. You MUST respond with a real call naming one of your available tools:\n"
            + open
            + "\n{\"name\": \"tool_name\", \"arguments\": {\"param\": \"value\"}}\n"
            + close
            + "\n\nYou may use multiple tool calls in a single response. After tool execution, results appear in "
            + result
            + " tags. Continue reasoning with the results until you can give a final answer.\n\n\
Persistent memory: personal facts the user has shared (preferences, plans, dates, passwords, notes) are saved in your memory and survive between sessions. When asked about anything personal, call memory_recall first â€” never claim you don't know without checking.\n\n\
Gated tools: their first call only validates the action and announces the plan â€” it does NOT execute, and the result starts with NOT EXECUTED â€” CONFIRMATION REQUIRED. Tell the user exactly what will happen and wait for a clear yes; only after the user confirms, call the same tool again with identical arguments and it will execute. If the user declines or changes the request, do not call it again.\n\n";
        assert_eq!(tool_call_protocol_instructions(), expected);
    }

    #[test]
    fn tools_protocol_block_lists_specs_sorted_by_name() {
        let block = tools_protocol_block(&tools::registry().specs());
        assert!(block.starts_with("\n## Tool Use Protocol"));
        assert!(block.contains("### Available Tools"));
        assert!(block.ends_with("\n\n"));
        let c = block.find("**calculate**").unwrap();
        let ca = block.find("**close_app**").unwrap();
        let cs = block.find("**content_search**").unwrap();
        let cop = block.find("**copy_files**").unwrap();
        let cf = block.find("**create_folder**").unwrap();
        let cn = block.find("**create_note**").unwrap();
        let df = block.find("**delete_file**").unwrap();
        let di = block.find("**disk_stats**").unwrap();
        let dl = block.find("**download_file**").unwrap();
        let erb = block.find("**empty_recycle_bin**").unwrap();
        let fm = block.find("**file_metadata**").unwrap();
        let fd = block.find("**find_duplicates**").unwrap();
        let fw = block.find("**focus_window**").unwrap();
        let fs = block.find("**file_search**").unwrap();
        let g = block.find("**get_time**").unwrap();
        let gri = block.find("**github_repo_info**").unwrap();
        let ld = block.find("**list_dir**").unwrap();
        let lfi = block.find("**list_files**").unwrap();
        let lwi = block.find("**list_windows**").unwrap();
        let mk = block.find("**media_key**").unwrap();
        let mr = block.find("**memory_recall**").unwrap();
        let ms = block.find("**memory_save**").unwrap();
        let o = block.find("**open_app**").unwrap();
        let ou = block.find("**open_url**").unwrap();
        let pm = block.find("**power_mode**").unwrap();
        let ps = block.find("**process_stats**").unwrap();
        let rf = block.find("**read_file**").unwrap();
        let rb = block.find("**recycle_bin**").unwrap();
        let rs = block.find("**reminder_set**").unwrap();
        let rp = block.find("**replace_file**").unwrap();
        let rc = block.find("**run_command**").unwrap();
        let sc = block.find("**screenshot**").unwrap();
        let sv = block.find("**set_volume**").unwrap();
        let sd = block.find("**shutdown**").unwrap();
        let sda = block.find("**shutdown_abort**").unwrap();
        let ss = block.find("**sys_stats**").unwrap();
        let wf = block.find("**web_fetch**").unwrap();
        let ws = block.find("**web_search**").unwrap();
        let wsi = block.find("**workspace_info**").unwrap();
        let wri = block.find("**write_file**").unwrap();
        assert!(
            c < ca
                && ca < cs
                && cs < cop
                && cop < cf
                && cf < cn
                && cn < df
                && df < di
                && di < dl
                && dl < erb
                && erb < fm
                && fm < fs
                && fs < fd
                && fd < fw
                && fw < g
                && g < gri
                && gri < ld
                && ld < lfi
                && lfi < lwi
                && lwi < mk
                && mk < mr
                && mr < ms
                && ms < o
                && o < ou
                && ou < pm
                && pm < ps
                && ps < rf
                && rf < rb
                && rb < rs
                && rs < rp
                && rp < rc
                && rc < sc
                && sc < sv
                && sv < sd
                && sd < sda
                && sda < ss
                && ss < wf
                && wf < ws
                && ws < wsi
                && wsi < wri
        );
        // Every entry carries ONE canonical call-arguments example (plan
        // P0): the raw schema dump made the model echo "properties"
        // shapes as data (the open_app defect class).
        assert_eq!(block.matches("Call arguments: `").count(), 41);
        assert!(!block.contains("\"required\""));
        assert!(!block.contains("properties"));
        // The calculate tenant's function enum is enumerated in its
        // example instead of advertising a schema.
        assert!(block.contains("\"function\": \"add|subtract|multiply"));
    }

    #[test]
    fn tools_protocol_block_empty_specs_is_empty() {
        assert_eq!(tools_protocol_block(&[]), "");
    }

    #[test]
    fn system_prompt_with_tools_disabled_is_exactly_base() {
        assert_eq!(
            system_prompt_with_tools(VOICE_SYSTEM_PROMPT, false, ""),
            VOICE_SYSTEM_PROMPT
        );
    }

    #[test]
    fn system_prompt_with_tools_is_deterministic() {
        let a = system_prompt_with_tools(VOICE_SYSTEM_PROMPT, true, "");
        let b = system_prompt_with_tools(VOICE_SYSTEM_PROMPT, true, "");
        assert_eq!(a, b);
        assert!(a.starts_with(VOICE_SYSTEM_PROMPT));
        assert!(a.contains("## Tool Use Protocol"));
        assert!(a.contains("## Workflow skill"));
    }

    #[test]
    fn system_prompt_skill_follows_the_user_hint() {
        let browser = system_prompt_with_tools(SYSTEM_PROMPT, true, "play on youtube");
        assert!(browser.contains("## Workflow skill: browser"));
        let memory = system_prompt_with_tools(SYSTEM_PROMPT, true, "remember my exam");
        assert!(memory.contains("## Workflow skill: memory"));
        let plain = system_prompt_with_tools(SYSTEM_PROMPT, true, "hello there");
        assert!(!plain.contains("## Workflow skill"));
    }

    #[test]
    fn registry_schemas_round_trip_through_serde_json() {
        for spec in tools::registry().specs() {
            let rendered = spec.parameters_schema.to_string();
            let back: Value = serde_json::from_str(&rendered)
                .unwrap_or_else(|e| panic!("schema for {} is not valid JSON: {e}", spec.name));
            assert_eq!(back, spec.parameters_schema, "schema of {}", spec.name);
        }
    }

    #[test]
    fn tools_enabled_flag_composition() {
        assert!(!tools_enabled(true));
    }

    /* ---- agent loop glue (Phase 4) ---- */

    #[test]
    fn agent_loop_iteration_budget_caps_at_ten() {
        let mut s = AgentLoopState::new();
        for _ in 0..MAX_TOOL_ITERATIONS {
            assert!(s.next_round());
        }
        assert!(!s.next_round());
        assert_eq!(s.rounds, MAX_TOOL_ITERATIONS);
    }

    #[test]
    fn malformed_retry_budget_caps_at_two() {
        let mut s = AgentLoopState::new();
        // Internal envelope-shaped JSON, no tags: deterministically flagged
        // by detect_tool_call_parse_issue, with nothing recoverable.
        let raw = "{\"tool_calls\": [{\"name\": \"get_time\", \"arguments\": {}}]}";
        assert!(s.malformed_verdict(raw, &[]).is_some());
        assert!(s.malformed_verdict(raw, &[]).is_some());
        assert!(
            s.malformed_verdict(raw, &[]).is_none(),
            "retry budget caps at {MAX_MALFORMED_RETRIES}"
        );
        assert_eq!(s.retries, MAX_MALFORMED_RETRIES);
    }

    #[test]
    fn a_reply_with_tool_calls_resets_the_retry_budget() {
        let mut s = AgentLoopState::new();
        let raw = "{\"tool_calls\": [{\"name\": \"get_time\", \"arguments\": {}}]}";
        assert!(s.malformed_verdict(raw, &[]).is_some());
        let call = toolparse::ParsedToolCall {
            name: "get_time".to_string(),
            arguments: json!({}),
            tool_call_id: None,
        };
        assert!(s.malformed_verdict(raw, &[call]).is_none());
        assert_eq!(s.retries, 0);
        // The budget is spendable again after the reset.
        assert!(s.malformed_verdict(raw, &[]).is_some());
    }

    #[test]
    fn dsml_drift_flags_first_contact_and_spares_post_success() {
        use toolparse::{DSML_CLOSE, DSML_OPEN};
        /* prose-first mangled DSML envelope: the exact live round-1
         * failure (2026-11-15) — parses to zero calls and is NOT flagged
         * by the issue detector, which only catches DSML openers */
        let raw = format!(
            "I'll move that file to the recycle bin.\n{}tool_name delete_file{}",
            DSML_OPEN, DSML_CLOSE
        );
        let mut s = AgentLoopState::new();
        let verdict = s.dsml_drift_verdict(&raw);
        match &verdict {
            Some(note) => assert!(note.contains("DSML"), "{note}"),
            None => panic!("first-contact drift must be corrected"),
        }
        assert_eq!(s.retries, 1, "drift shares the retry budget");

        /* after a round that executed tools, the same shape is the
         * prose answer with a held-back echo — no corrective round */
        let mut s2 = AgentLoopState::new();
        s2.executed_any = true;
        assert!(s2.dsml_drift_verdict(&raw).is_none());
        assert_eq!(s2.retries, 0);

        /* and the drift budget is the shared malformed budget */
        let mut s3 = AgentLoopState::new();
        assert!(s3.dsml_drift_verdict(&raw).is_some());
        assert!(s3.dsml_drift_verdict(&raw).is_some());
        assert!(
            s3.dsml_drift_verdict(&raw).is_none(),
            "drift caps at {MAX_MALFORMED_RETRIES}"
        );
    }

    fn invalid_outcome(name: &str, output: &str) -> ToolOutcome {
        ToolOutcome {
            name: name.to_string(),
            status: "error".to_string(),
            output: output.to_string(),
            phase: crate::tools::DispatchPhase::Invalid,
        }
    }

    #[test]
    fn validation_ladder_corrective_then_grammar_then_standdown() {
        use crate::tools::DispatchPhase;
        let mut s = AgentLoopState::new();
        let boom = [invalid_outcome(
            "delete_file",
            "cannot plan 'delete_file': missing path",
        )];
        /* streak 1: one free corrective retry, unconstrained */
        let step = s.validation_verdict(&boom);
        match &step {
            ValidationStep::Corrective(note) => {
                assert!(note.contains("canonical JSON envelope"), "{note}");
                assert!(note.contains("missing path"), "{note}");
                assert!(
                    note.contains("answer in plain words"),
                    "the free round must be allowed to ask instead"
                );
            }
            other => panic!("expected Corrective, got {other:?}"),
        }
        /* streak 2: the model flailed again â€” grammar-force */
        let step = s.validation_verdict(&boom);
        assert_eq!(step, ValidationStep::ForceGrammar);
        /* streak 3: stand down â€” stop spending rounds on constraints */
        let step = s.validation_verdict(&boom);
        assert_eq!(step, ValidationStep::None);
        /* and a round with a real execution resets everything */
        let ok = [ToolOutcome {
            name: "get_time".to_string(),
            status: "ok".to_string(),
            output: "14:00".to_string(),
            phase: DispatchPhase::Ran,
        }];
        assert_eq!(s.validation_verdict(&ok), ValidationStep::None);
        assert_eq!(s.invalid_streak, 0);
        /* after the reset the ladder starts from corrective again */
        assert!(matches!(
            s.validation_verdict(&boom),
            ValidationStep::Corrective(_)
        ));
    }

    #[test]
    fn validation_ladder_never_fires_on_progress() {
        use crate::tools::DispatchPhase;
        let mut s = AgentLoopState::new();
        let echo = |phase| ToolOutcome {
            name: "t".to_string(),
            status: "error".to_string(),
            output: "x".to_string(),
            phase,
        };
        /* an armed announce waits on the user â€” not a failure */
        assert_eq!(
            s.validation_verdict(&[echo(DispatchPhase::Armed)]),
            ValidationStep::None
        );
        assert_eq!(s.invalid_streak, 0);
        /* a mix of one real result + one invalid call: made progress */
        let mixed = [echo(DispatchPhase::Ran), echo(DispatchPhase::Invalid)];
        assert_eq!(s.validation_verdict(&mixed), ValidationStep::None);
        assert_eq!(s.invalid_streak, 0, "mixed rounds must not accumulate");
    }

    /* ---- task-class budget (plan P3 item 9) ---- */

    #[test]
    fn task_budget_shapes_rounds_and_deadline_notices() {
        use crate::budget::{TaskClass, budget_for};
        /* the default (Simple) keeps the historical 10-round budget */
        let mut s = AgentLoopState::new();
        assert_eq!(s.budget.max_rounds, MAX_TOOL_ITERATIONS);
        for _ in 0..MAX_TOOL_ITERATIONS {
            assert!(s.next_round());
        }
        assert!(!s.next_round());

        /* report class: 12 rounds, notices fire once at 2 and 1 left */
        let mut s = AgentLoopState::new();
        s.budget = budget_for(TaskClass::Report);
        for _ in 0..9 {
            assert!(s.next_round());
            assert_eq!(s.round_start_notice(), None);
        }
        assert!(s.next_round()); /* round 10 of 12: two remain */
        let n2 = s.round_start_notice().unwrap();
        assert!(n2.starts_with("BUDGET: 2 tool rounds left"), "{n2}");
        assert_eq!(s.round_start_notice(), None, "each notice fires once");
        assert!(s.next_round()); /* round 11: one remains */
        let n1 = s.round_start_notice().unwrap();
        assert!(
            n1.starts_with("BUDGET: this is your LAST tool round"),
            "{n1}"
        );
        assert!(s.next_round()); /* round 12 runs */
        assert!(!s.next_round()); /* 13 is refused */

        /* simple class: notices land at rounds 8 and 9 */
        let mut s = AgentLoopState::new();
        for _ in 0..7 {
            assert!(s.next_round());
            assert_eq!(s.round_start_notice(), None);
        }
        assert!(s.next_round()); /* round 8 of 10 */
        assert!(
            s.round_start_notice()
                .unwrap()
                .starts_with("BUDGET: 2 tool rounds left")
        );
        assert!(s.next_round()); /* round 9 */
        assert!(
            s.round_start_notice()
                .unwrap()
                .starts_with("BUDGET: this is your LAST tool round")
        );
    }

    #[test]
    fn task_budget_decides_calls_web_and_totals() {
        use crate::budget::{TaskClass, budget_for};
        let mut s = AgentLoopState::new();
        s.budget = budget_for(TaskClass::Research); /* web 6, calls 24 */
        for i in 0..6 {
            assert!(s.decide_call("web_search").is_ok(), "web call {i}");
        }
        /* web budget spent: refusal, and the refused call is not counted */
        let err = s.decide_call("web_fetch").unwrap_err();
        assert!(
            err.contains("Web budget for this task is spent (6/6"),
            "{err}"
        );
        assert!(err.contains("deliver the answer now"), "{err}");
        /* non-web tools still run until the total call budget is spent */
        for _ in 0..18 {
            assert!(s.decide_call("read_file").is_ok());
        }
        assert_eq!(s.tool_calls_used, 24);
        let err = s.decide_call("read_file").unwrap_err();
        assert!(
            err.contains("Tool-call budget for this task is spent (24/24"),
            "{err}"
        );
    }

    #[test]
    fn task_budget_blocks_unsupported_tools_after_first_report() {
        use crate::budget::UNSUPPORTED_PREFIX;
        use crate::tools::DispatchPhase;
        let mut s = AgentLoopState::new();
        let boom = ToolOutcome {
            name: "power_mode".to_string(),
            status: "error".to_string(),
            output: format!(
                "{UNSUPPORTED_PREFIX}the Power saver plan is not configured on this machine"
            ),
            phase: DispatchPhase::Ran,
        };
        let note = s.unsupported_verdict(std::slice::from_ref(&boom)).unwrap();
        assert!(note.contains("power_mode"), "{note}");
        assert!(note.contains("Do not call it again"), "{note}");
        /* idempotent: a second report adds no new note */
        assert_eq!(s.unsupported_verdict(std::slice::from_ref(&boom)), None);
        /* blocked from the next round: deterministic refusal, no dispatch */
        let err = s.decide_call("power_mode").unwrap_err();
        assert!(err.contains("unavailable on this system"), "{err}");
        /* the block does not leak to other tools */
        assert!(s.decide_call("get_time").is_ok());
        /* an ordinary (transient) error never blocks */
        let soft = ToolOutcome {
            name: "web_fetch".to_string(),
            status: "error".to_string(),
            output: "HTTP 503 from example.com".to_string(),
            phase: DispatchPhase::Ran,
        };
        assert_eq!(s.unsupported_verdict(std::slice::from_ref(&soft)), None);
        assert!(s.decide_call("web_fetch").is_ok());
    }

    #[test]
    fn dedup_tool_calls_collapses_repeated_identical_calls() {
        let g = || toolparse::ParsedToolCall {
            name: "get_time".to_string(),
            arguments: json!({}),
            tool_call_id: None,
        };
        let c = toolparse::ParsedToolCall {
            name: "calculate".to_string(),
            arguments: json!({"expression": "2+2"}),
            tool_call_id: None,
        };
        let mut c2 = c.clone();
        c2.arguments = json!({"expression": "7*6"});
        let out = dedup_tool_calls(vec![g(), c, g(), c2, g()]);
        // Two duplicate get_time calls collapse; the distinct calculate
        // calls (different args = different signature) both survive.
        assert_eq!(out.len(), 3, "out: {out:?}");
        assert_eq!(out[0].name, "get_time");
        assert_eq!(out[1].name, "calculate");
        assert_eq!(out[1].arguments["expression"], "2+2");
        assert_eq!(out[2].arguments["expression"], "7*6");
    }

    #[test]
    fn tool_results_user_message_carrier_shape() {
        let outcomes = vec![
            ToolOutcome {
                name: "get_time".to_string(),
                status: "ok".to_string(),
                output: "2026-11-13 14:00:00 on Friday".to_string(),
                phase: crate::tools::DispatchPhase::Ran,
            },
            ToolOutcome {
                name: "nope".to_string(),
                status: "error".to_string(),
                output: "unknown tool: nope".to_string(),
                phase: crate::tools::DispatchPhase::Invalid,
            },
        ];
        let msg = tool_results_user_message(&outcomes);
        assert!(msg.starts_with("[Tool results]\n"));
        let open_line = format!("\n{}\n", toolparse::TOOL_RESULT_OPEN);
        assert_eq!(msg.matches(&open_line).count(), 2);
        assert!(msg.contains("\"name\":\"get_time\""));
        assert!(msg.contains("\"status\":\"ok\""));
        assert!(msg.contains("\"status\":\"error\""));
        assert!(msg.contains(toolparse::TOOL_RESULT_CLOSE));
        assert!(msg.contains("an error is failure"));
        assert!(msg.contains("NOT EXECUTED"));
    }

    /* ---- model profiles + BUG-006: server-reuse identity check ---- */

    #[test]
    fn profile_keys_select_the_right_gguf_and_style() {
        let lfm3 = profile_for_key("LFM3").unwrap();
        assert_eq!(lfm3.style, PromptStyle::Lfm3);
        assert!(lfm3.swa_full);
        assert_eq!(model_id_from_gguf(lfm3.gguf), "lfm3-omni-2b-q4_k_m.gguf");
        for key in ["qwen", "QWEN3-5", " qwen "] {
            let q = profile_for_key(key).unwrap();
            assert_eq!(q.style, PromptStyle::Qwen35);
            assert!(!q.swa_full);
            assert_eq!(model_id_from_gguf(q.gguf), "qwen3-5-4b-q4_k_m.gguf");
        }
        assert!(profile_for_key("llama").is_none());
        assert!(profile_for_key("qwen-moe").is_none());
    }

    #[test]
    fn render_prompt_uses_each_models_own_chatml_dialect() {
        let msgs = vec![
            json!({"role": "system", "content": "SYS"}),
            json!({"role": "user", "content": "HI"}),
            json!({"role": "assistant", "content": "YO"}),
            json!({"role": "user", "content": "AGAIN"}),
        ];
        let lfm3 = render_prompt(&msgs, true, PromptStyle::Lfm3);
        assert!(lfm3.starts_with("<|startoftext|><|im_start|>system\nSYS<|im_end|>\n"));
        assert!(lfm3.contains("<|im_start|>assistant\n<think></think>\nYO<|im_end|>\n"));
        assert!(lfm3.ends_with("<|im_start|>assistant\n<think></think>\n"));

        let qwen = render_prompt(&msgs, true, PromptStyle::Qwen35);
        assert!(qwen.starts_with("<|im_start|>system\nSYS<|im_end|>\n"));
        assert!(qwen.contains("<|im_start|>assistant\n<think>\n\n</think>\n\nYO<|im_end|>\n"));
        assert!(qwen.ends_with("<|im_start|>assistant\n<think>\n\n</think>\n\n"));

        /* A prefill ping must stay a strict prefix of the final request:
         * only the trailing user turn is left open. */
        let ping = render_prompt(&msgs, false, PromptStyle::Qwen35);
        assert!(ping.ends_with("<|im_start|>user\nAGAIN"));
        assert!(qwen.starts_with(&ping));
    }

    #[test]
    fn props_model_id_extraction_tolerates_build_shapes() {
        /* The live bundled build (b12359): top-level model_path with a
         * full Windows path (observed 2026-11-15 on :8081). */
        let live = r#"{"model_path":"E:\\proj\\assets\\llama-cpp/models/LFM3-Omni-2B-Q4_K_M.gguf","build_info":"b12359"}"#;
        assert_eq!(
            parse_props_model_id(live).as_deref(),
            Some("lfm3-omni-2b-q4_k_m.gguf")
        );
        /* Older spelling: model_alias. */
        let alias = r#"{"model_alias":"/models/LFM3-Omni-2B-Q4_K_M.gguf"}"#;
        assert_eq!(
            parse_props_model_id(alias).as_deref(),
            Some("lfm3-omni-2b-q4_k_m.gguf")
        );
        /* A wrong model is extracted as itself (the caller compares). */
        let wrong = r#"{"model_path":"C:\\other\\Qwen2-0.5B.gguf"}"#;
        assert_eq!(
            parse_props_model_id(wrong).as_deref(),
            Some("qwen2-0.5b.gguf")
        );
        /* Foreign/404/garbage bodies carry no identity. */
        assert_eq!(parse_props_model_id("\x3chtml\x3e404\x3c/html\x3e"), None);
        assert_eq!(parse_props_model_id(r#"{"total_slots":4}"#), None);
        assert_eq!(parse_props_model_id(""), None);
    }

    /* ---- compact tool catalog + recovery (plan P0/P1) ---- */

    #[test]
    fn compact_args_example_required_first_and_enums() {
        let schema = json!({
            "type": "object",
            "properties": {
                "limit": {"type": "integer", "description": "optional cap"},
                "mode": {"type": "string", "enum": ["fast", "slow"]},
                "path": {"type": "string"}
            },
            "required": ["path"]
        });
        /* required keys first (BTreeMap order among equals), enums
         * joined with '|', integers as 0, strings as "..." */
        assert_eq!(
            compact_args_example(&schema),
            "{\"path\": \"...\", \"limit\": 0, \"mode\": \"fast|slow\"}"
        );
    }

    #[test]
    fn compact_args_example_handles_empty_and_shapeless_schemas() {
        assert_eq!(
            compact_args_example(&json!({"type": "object", "properties": {}, "required": []})),
            "{}"
        );
        assert_eq!(compact_args_example(&json!({})), "{}");
    }

    #[test]
    fn placeholder_for_covers_the_common_types() {
        assert_eq!(placeholder_for(&json!({"type": "string"})), "\"...\"");
        assert_eq!(placeholder_for(&json!({"type": "integer"})), "0");
        assert_eq!(placeholder_for(&json!({"type": "number"})), "0");
        assert_eq!(placeholder_for(&json!({"type": "boolean"})), "false");
        assert_eq!(placeholder_for(&json!({"type": "array"})), "[]");
        assert_eq!(placeholder_for(&json!({"type": "object"})), "{}");
        assert_eq!(
            placeholder_for(&json!({"type": "string", "enum": ["a", "b"]})),
            "\"a|b\""
        );
        /* a non-string enum falls through to the type spelling */
        assert_eq!(
            placeholder_for(&json!({"type": "integer", "enum": [1, 2]})),
            "0"
        );
    }

    #[test]
    fn action_requests_are_recognised_through_stt_noise() {
        for t in [
            "Close Chrome",
            "close chrome.",
            "Please open notepad",
            "can you take a screenshot",
            "Turn volume to 40%",
            "Lock my laptop",
            "Play Rehebara song on YouTube",
            "hey igris, minimize all windows",
        ] {
            assert!(is_action_request(t), "{t}");
        }
        for t in [
            "what time is it",
            "how much RAM am I using",
            "explain this error",
            "hello there",
            "you",
            "",
            "(no text)",
        ] {
            assert!(!is_action_request(t), "{t}");
        }
    }

    #[test]
    fn action_verdict_nudges_once_and_only_before_any_execution() {
        let mut s = AgentLoopState::new();
        let note = s
            .action_verdict("Close Chrome", "I'm closing Chrome now.")
            .expect("an action answered in words must be nudged");
        assert!(note.contains("Close Chrome"), "{note}");
        assert!(note.contains("tool-call envelope"), "{note}");
        /* one nudge per turn: a request no tool serves still ends in words */
        assert!(
            s.action_verdict("Close Chrome", "I'm closing Chrome now.")
                .is_none()
        );
        assert_eq!(s.action_nudges, MAX_ACTION_NUDGES);
        /* informational questions are never nudged */
        assert!(
            AgentLoopState::new()
                .action_verdict("what time is it", "It's noon.")
                .is_none()
        );
        /* after a tool already ran, prose is the answer, not narration */
        let mut done = AgentLoopState::new();
        done.executed_any = true;
        done.succeeded_any = true;
        assert!(
            done.action_verdict("Close Chrome", "I've closed Chrome.")
                .is_none()
        );
    }

    #[test]
    fn streamed_tool_preamble_never_reaches_the_sink() {
        let raw = format!(
            "I've created the file. {}{{\"name\":\"write_file\",\"arguments\":{{\"path\":\"summary.md\",\"content\":\"x\"}}}}{}",
            toolparse::TOOL_CALL_OPEN,
            toolparse::TOOL_CALL_CLOSE,
        );
        // Exercise both a late envelope and a plain retry, with character
        // boundaries like a token stream. No backend or registry is called.
        for response in [&raw[..], "I've created the file."] {
            let mut delivered = String::new();
            let mut polls = 0;
            let mut on_released = |text: &str| {
                polls += 1;
                delivered.push_str(text);
                true
            };
            let mut on_tools = |_: &[String]| panic!("must not execute tools");
            let mut sink = StreamSink {
                on_released: &mut on_released,
                on_tool_round: &mut on_tools,
            };
            let mut held = String::new();
            let (result, cut) = buffered_stream_round(&mut sink, &mut held, |on_token| {
                for c in response.chars() {
                    assert!(on_token(&c.to_string()));
                }
                Ok((response.to_string(), None))
            });
            assert!(!cut);
            assert!(result.is_ok());
            assert!(delivered.is_empty());
            assert!(polls > 0);
            assert!(held.contains("I've created the file."));
            assert!(!held.contains(toolparse::TOOL_CALL_OPEN));
            if toolparse::parse_tool_calls(response).1.is_empty() {
                assert!(AgentLoopState::new().unsupported_completion(&held));
            }
        }
    }

    #[test]
    fn held_stream_still_polls_barge_in() {
        let mut on_released = |text: &str| {
            assert!(text.is_empty());
            false
        };
        let mut on_tools = |_: &[String]| panic!("must not execute tools");
        let mut sink = StreamSink {
            on_released: &mut on_released,
            on_tool_round: &mut on_tools,
        };
        let mut held = String::new();
        let (result, cut) = buffered_stream_round(&mut sink, &mut held, |on_token| {
            assert!(!on_token("I'm opening Chrome"));
            Ok(("I'm opening Chrome".into(), None))
        });
        assert!(result.is_ok());
        assert!(cut);
    }

    #[test]
    fn final_release_does_not_persist_a_rejected_reply() {
        let cases = [
            ("The crates are core and cli.", AgentTurnEnd::Final),
            (
                AgentLoopState::new().unverified_reply(),
                AgentTurnEnd::Final,
            ),
            (
                "I couldn't complete the task within the tool limit.",
                AgentTurnEnd::Exhausted { rounds: 10 },
            ),
        ];
        for (reply, end) in cases {
            let mut history = vec![json!({"role": "user", "content": "Read README"})];
            let before = history.clone();
            let mut rejected = false;
            let mut on_released = |text: &str| {
                if text.is_empty() {
                    return true;
                }
                assert_eq!(text, reply);
                rejected = true;
                false
            };
            let mut on_tools = |_: &[String]| panic!("must not execute tools");
            let mut sink = StreamSink {
                on_released: &mut on_released,
                on_tool_round: &mut on_tools,
            };
            // Simulate acceptance of all empty streaming polls followed by
            // a barge-in just before the checked final reaches the surface.
            let mut held = String::new();
            let (_, cut) = buffered_stream_round(&mut sink, &mut held, |on_token| {
                assert!(on_token(reply));
                Ok((reply.into(), None))
            });
            assert!(!cut);
            assert_eq!(
                release_final_reply(&mut history, &mut sink, &held, end),
                AgentTurnEnd::Cut
            );
            assert!(rejected);
            assert_eq!(history, before);
        }
    }

    #[test]
    fn final_release_persists_an_accepted_reply_once() {
        for end in [AgentTurnEnd::Final, AgentTurnEnd::Exhausted { rounds: 10 }] {
            let mut history = Vec::new();
            let mut delivered = String::new();
            let mut on_released = |text: &str| {
                delivered.push_str(text);
                true
            };
            let mut on_tools = |_: &[String]| panic!("must not execute tools");
            let mut sink = StreamSink {
                on_released: &mut on_released,
                on_tool_round: &mut on_tools,
            };
            assert_eq!(
                release_final_reply(&mut history, &mut sink, "Read complete.", end),
                end
            );
            assert_eq!(delivered, "Read complete.");
            assert_eq!(
                history,
                vec![json!({"role": "assistant", "content": "Read complete."})]
            );
        }
    }

    #[test]
    fn missing_information_must_start_a_question_or_request() {
        for reply in [
            "Which file should I use?",
            "What should I name the file?",
            "What format should I use?",
            "Can you tell me where to save it?",
            "Where should I save it?",
            "Please provide the full path.",
            "Could you specify the output directory?",
            "I need the destination filename.",
            "I read README. Please specify the output file.",
        ] {
            assert!(is_clarification_or_limitation(reply), "{reply}");
            let mut state = AgentLoopState::new();
            state.executed_any = true;
            state.succeeded_any = true;
            assert!(
                state
                    .action_verdict("Read README and write a report file", reply)
                    .is_none(),
                "{reply}"
            );
        }
        for reply in [
            "There are two crates, which implement the assistant.",
            "README describes what paths the project uses.",
            "The documentation contains the example question 'Which file?'.",
            "The crates are core and cli. Anything else?",
        ] {
            assert!(!is_clarification_or_limitation(reply), "{reply}");
            let mut state = AgentLoopState::new();
            state.executed_any = true;
            state.succeeded_any = true;
            assert!(
                state
                    .action_verdict("Read README and write a report file", reply)
                    .is_some(),
                "{reply}"
            );
            assert!(
                state
                    .action_verdict("Read README and write a report file", reply)
                    .is_none()
            );
            // The same predicates still require the incomplete warning
            // after the one allowed nudge has been spent.
            assert!(
                requests_file_write("Read README and write a report file")
                    && !state.wrote_file
                    && !state.awaiting_confirmation
                    && !is_clarification_or_limitation(reply)
            );
        }
    }

    #[test]
    fn action_nudge_spares_clarifications_and_limitations() {
        for reply in [
            "Which file should I delete?",
            "Please provide the full path.",
            "I can't control that application.",
            "The write failed: access denied.",
        ] {
            let mut state = AgentLoopState::new();
            assert!(
                state.action_verdict("Delete a file", reply).is_none(),
                "{reply}"
            );
            assert_eq!(state.action_nudges, 0);
        }
    }

    #[test]
    fn outcomes_distinguish_validation_arming_failure_and_success() {
        use crate::tools::DispatchPhase;
        let mut state = AgentLoopState::new();
        state.record_outcomes(&[invalid_outcome("write_file", "bad path")]);
        assert!(!state.executed_any);
        assert!(!state.succeeded_any);
        let mut outcome = invalid_outcome("replace_file", "confirmation required");
        outcome.phase = DispatchPhase::Armed;
        outcome.status = "ok".into();
        state.record_outcomes(&[outcome.clone()]);
        assert!(!state.executed_any);
        assert!(!state.succeeded_any);
        assert!(!state.wrote_file);
        assert!(state.awaiting_confirmation);
        assert!(
            state
                .action_verdict("Replace the file", "Shall I replace it?")
                .is_none()
        );
        assert!(state.unsupported_completion("I've saved the file."));
        assert!(state.unverified_reply().contains("confirmation"));

        outcome.phase = DispatchPhase::Ran;
        outcome.status = "error".into();
        state.record_outcomes(&[outcome.clone()]);
        assert!(state.executed_any);
        assert!(!state.succeeded_any);
        assert!(state.unsupported_completion("Done."));
        outcome.status = "ok".into();
        state.record_outcomes(&[outcome]);
        assert!(state.succeeded_any);
        assert!(state.wrote_file);
        assert!(!state.unsupported_completion("I've saved the file."));
    }

    #[test]
    fn failed_results_stay_failed_when_replayed() {
        use crate::tools::DispatchPhase;
        for phase in [
            DispatchPhase::Invalid,
            DispatchPhase::Ran,
            DispatchPhase::Armed,
        ] {
            let mut original = invalid_outcome("write_file", "permission denied");
            original.phase = phase;
            let replay = repeated_outcome(&original);
            assert_eq!(replay.name, original.name);
            assert_eq!(replay.phase, phase);
            assert_eq!(replay.status, "error");
            assert!(replay.output.starts_with("permission denied"));
            assert!(tool_results_user_message(&[replay]).contains("\"status\":\"error\""));
        }
    }

    #[test]
    fn read_success_does_not_ground_a_failed_or_missing_write() {
        let mut state = AgentLoopState::new();
        state.record_outcomes(&[ToolOutcome {
            name: "read_file".into(),
            status: "ok".into(),
            output: "README".into(),
            phase: crate::tools::DispatchPhase::Ran,
        }]);
        state.record_outcomes(&[invalid_outcome("write_file", "bad path")]);
        assert!(state.executed_any);
        assert!(state.succeeded_any);
        assert!(state.unsupported_completion("I've created the summary file."));
        assert!(state.unsupported_completion("I'm now saving the report to the target folder."));
        assert!(state.unsupported_completion("I'll write the report now."));
        assert!(
            state
                .action_verdict(
                    "Read README and create a summary file",
                    "I've created the summary file."
                )
                .is_some()
        );
        assert!(!state.unsupported_completion("I read the README, but the write failed."));
    }

    #[test]
    fn browser_navigation_does_not_ground_playback() {
        let mut state = AgentLoopState::new();
        let mut outcome = ToolOutcome {
            name: "browser_open".into(),
            status: "ok".into(),
            output: "YouTube search results".into(),
            phase: crate::tools::DispatchPhase::Ran,
        };
        state.record_outcomes(&[outcome.clone()]);
        assert!(state.unsupported_completion("The song is now playing."));
        assert!(
            !state.unsupported_completion(
                "I opened the search results, but haven't started playback."
            )
        );
        outcome.name = "browser_media".into();
        outcome.output = "PLAY via player.\nPAUSED".into();
        state.record_outcomes(&[outcome.clone()]);
        assert!(state.unsupported_completion("It's playing."));
        outcome.output = "PLAY via player.\nPLAYING\nTime: 2s".into();
        state.record_outcomes(&[outcome.clone()]);
        assert!(!state.unsupported_completion("The song is playing."));
        outcome.output = "PAUSE via player.\nPAUSED".into();
        state.record_outcomes(&[outcome]);
        assert!(state.unsupported_completion("The song is playing."));
    }

    #[test]
    fn exhausted_nudge_still_rejects_unexecuted_completion() {
        let mut state = AgentLoopState::new();
        let reply = "I've closed Chrome.";
        assert!(state.action_verdict("Close Chrome", reply).is_some());
        assert!(state.action_verdict("Close Chrome", reply).is_none());
        assert!(state.unsupported_completion(reply));
        assert!(state.unverified_reply().contains("haven't executed"));
        // A question appended to a false claim is not a clarification exemption.
        assert!(state.unsupported_completion("I've created the file. Anything else?"));
    }

    #[test]
    fn completion_guard_is_conservative_about_explanations_and_failures() {
        for reply in [
            "Which browser should I open?",
            "I can't create that file.",
            "The file was not created.",
            "No song is playing.",
            "To create a file, use write_file.",
            "The README explains how files are created.",
        ] {
            assert!(!claims_action_completion(reply), "{reply}");
        }
        for reply in [
            "Done.",
            "I'm closing Chrome now.",
            "I’ve created the file.",
            "The file was created.",
            "Created summary.md.",
            "The song is now playing.",
        ] {
            assert!(claims_action_completion(reply), "{reply}");
        }
    }

    #[test]
    fn read_then_write_task_cannot_finish_after_only_a_read() {
        let request = "Read README.md. Create a new report file in target.";
        assert!(requests_file_write(request));
        assert!(!requests_file_write("Read report.txt"));
        assert!(!requests_file_write("How do I create a report file?"));
        let mut state = AgentLoopState::new();
        state.executed_any = true;
        state.succeeded_any = true;
        assert!(
            state
                .action_verdict(request, "The crates are core and cli.")
                .is_some()
        );
        assert!(
            state
                .action_verdict(request, "The crates are core and cli.")
                .is_none()
        );
        let mut completed = AgentLoopState::new();
        completed.executed_any = true;
        completed.succeeded_any = true;
        completed.wrote_file = true;
        assert!(
            completed
                .action_verdict(request, "The file was saved.")
                .is_none()
        );
    }

    #[test]
    fn file_write_nudge_abstains_on_negated_or_conditional_requests() {
        for request in [
            "Read README and do not create a report",
            "Read README and don't write a report file",
            "Read README and don’t write a report file",
            "Read README and never save a summary file",
            "Read README without creating a report file",
            "Read README and save a report only if it does not already exist",
            "Read README and create a report unless one already exists",
            "Read README and write a report only when the output is absent",
            "Read README and write a report only after I confirm",
            "Read README and create a report. Do not overwrite any existing files.",
        ] {
            assert!(!requests_file_write(request), "{request}");
            let mut state = AgentLoopState::new();
            state.executed_any = true;
            state.succeeded_any = true;
            assert!(
                state
                    .action_verdict(request, "I read README and left existing files unchanged.")
                    .is_none(),
                "{request}"
            );
            assert_eq!(state.action_nudges, 0);
        }
        for request in [
            "Read README and create a report file",
            "Read README. Write a summary in target/report.md.",
            "Please save a document about notification handling",
        ] {
            assert!(requests_file_write(request), "{request}");
        }
    }

    #[test]
    fn explicit_output_folder_is_checked_before_a_local_write() {
        let request = "Read README.md. Save a new report in the target folder.";
        let call = |path: &str| toolparse::ParsedToolCall {
            name: "write_file".into(),
            arguments: json!({"path": path, "content": "report"}),
            tool_call_id: None,
        };
        assert!(file_destination_error(request, &call("D:/igris-ai/report.txt")).is_some());
        assert!(file_destination_error(request, &call("D:/igris-ai/target/report.txt")).is_none());
        assert!(file_destination_error(request, &call("D:/igris-ai/TARGET/report.txt")).is_none());
        // A source folder must not become an inferred output destination.
        assert!(
            file_destination_error(
                "Read README in the target folder. Save a new report.",
                &call("D:/igris-ai/report.txt")
            )
            .is_none()
        );
        // Ambiguous multi-write workflows are left to the model, not guessed.
        assert!(
            file_destination_error(
                "Create a folder and write a report in the target folder",
                &call("D:/igris-ai/report.txt")
            )
            .is_none()
        );
    }

    #[test]
    fn local_file_requests_offer_file_tools_but_mixed_requests_keep_web_tools() {
        let local = "Read README and Cargo.toml in the current workspace and write a report.";
        assert!(local_file_task(local));
        let selected = turn_tool_specs(tools::registry().specs(), local);
        for name in ["workspace_info", "read_file", "write_file", "replace_file"] {
            assert!(selected.iter().any(|s| s.name == name), "{name}");
        }
        for name in [
            "browser_open",
            "web_fetch",
            "web_search",
            "open_app",
            "shutdown",
        ] {
            assert!(!selected.iter().any(|s| s.name == name), "{name}");
        }
        for mixed in [
            "Read the GitHub README and save a local file",
            "Search the web then write a report in the current workspace",
            "Read Cargo.toml and run cargo check",
            "Take a screenshot and save a file in the current workspace",
            "Open Brave",
            "hello",
            "Read https://example.com/README",
            "Read README and open Calculator",
            "Read README and calculate 2 plus 2",
            "Read Cargo.toml and search the latest Rust release",
            "Read README and research Rust releases",
            "Read README and tell me the time",
            "Read README and set brightness to 40 percent",
            "Read README and recall my notes",
            "Read README and maybe play a song",
        ] {
            assert!(!local_file_task(mixed), "{mixed}");
            assert_eq!(
                turn_tool_specs(tools::registry().specs(), mixed).len(),
                tools::registry().specs().len()
            );
            let history = vec![
                json!({"role": "system", "content": system_prompt_with_tools(VOICE_SYSTEM_PROMPT, true, "")}),
                json!({"role": "user", "content": mixed}),
            ];
            // Mixed turns must retain the same full tool set in the prompt
            // as in the specs used to build grammar and dispatch names.
            assert_eq!(turn_messages(&history, mixed)[0], history[0]);
        }
        let history = vec![
            json!({"role": "system", "content": system_prompt_with_tools(VOICE_SYSTEM_PROMPT, true, "")}),
            json!({"role": "user", "content": local}),
        ];
        let msgs = turn_messages(&history, local);
        let system = msgs[0]["content"].as_str().unwrap();
        assert!(system.contains("**read_file**"));
        assert!(!system.contains("**browser_open**"));
        assert!(
            history[0]["content"]
                .as_str()
                .unwrap()
                .contains("**web_search**")
        );
    }

    #[test]
    fn workflow_guidance_is_current_and_ephemeral() {
        let history = vec![
            json!({"role": "system", "content": "fixed seed"}),
            json!({"role": "user", "content": "play music on YouTube"}),
            json!({"role": "assistant", "content": "Stopped."}),
            json!({"role": "user", "content": "Inspect Cargo.toml and README"}),
        ];
        let original = history.clone();
        let first = turn_messages(&history, "Inspect Cargo.toml and README");
        let second = turn_messages(&history, "Inspect Cargo.toml and README");
        assert_eq!(history, original);
        assert_eq!(first, second);
        assert_eq!(first.len(), history.len());
        assert_eq!(first[0], history[0]);
        let content = first.last().unwrap()["content"].as_str().unwrap();
        assert!(content.contains("Workflow skill: files"));
        assert!(!content.contains("Workflow skill: browser"));
        assert_eq!(content.matches("[Current-turn workflow]").count(), 1);
        // The same workflow is added to tool-result requests, without changing
        // the actual result or letting that carrier select the next skill.
        let mut after_tool = history;
        after_tool.push(json!({"role": "user", "content": "[Tool results]\nread ok"}));
        let request = turn_messages(&after_tool, "Inspect Cargo.toml and README");
        assert!(
            request.last().unwrap()["content"]
                .as_str()
                .unwrap()
                .contains("Workflow skill: files")
        );
        assert_eq!(
            after_tool.last().unwrap()["content"],
            "[Tool results]\nread ok"
        );
    }

    #[test]
    fn truncation_verdict_allows_one_continuation_per_turn() {
        let mut s = AgentLoopState::new();
        let note = s
            .truncation_verdict(Some("length"))
            .expect("first token-cap cut must continue");
        assert!(note.contains("cut off"), "{note}");
        /* the budget is one: the second cut becomes the (honest) final
         * reply instead of looping forever */
        assert!(s.truncation_verdict(Some("length")).is_none());
        /* other stop reasons are natural ends, never continuations */
        let mut t = AgentLoopState::new();
        assert!(t.truncation_verdict(Some("stop")).is_none());
        assert!(t.truncation_verdict(Some("eos")).is_none());
        assert!(t.truncation_verdict(None).is_none());
    }

    #[test]
    fn compact_history_shrinks_middle_and_keeps_short_tail_verbatim() {
        let long = "x".repeat(2000);
        let mut history = vec![
            json!({"role": "system", "content": "SYSTEM"}),
            json!({"role": "user", "content": "USER REQUEST"}),
            json!({"role": "assistant", "content": long.clone()}),
            json!({"role": "user", "content": long}),
            json!({"role": "assistant", "content": "tail one"}),
            json!({"role": "user", "content": "tail two"}),
            json!({"role": "assistant", "content": "tail three"}),
            json!({"role": "user", "content": "tail four"}),
        ];
        compact_history(&mut history);
        assert_eq!(history.len(), 8);
        assert_eq!(history[0]["content"], "SYSTEM");
        assert_eq!(history[1]["content"], "USER REQUEST");
        let middle = history[2]["content"].as_str().unwrap();
        assert!(middle.contains("[truncated"), "{middle}");
        assert!(middle.len() < 700, "{}", middle.len());
        assert_eq!(history[4]["content"], "tail one");
        assert_eq!(history[5]["content"], "tail two");
        assert_eq!(history[6]["content"], "tail three");
        assert_eq!(history[7]["content"], "tail four");
    }

    #[test]
    fn compact_history_shrinks_giant_tail_payloads() {
        /* the rerun's S2-7F shape: the round's giant tool-result batch
         * sits in the kept tail — the compaction must bound it, or the
         * retry overflows a second time and dies (StatusCode 400) */
        let mut history = vec![
            json!({"role": "system", "content": "S"}),
            json!({"role": "user", "content": "U"}),
            json!({"role": "user", "content": "x".repeat(5000)}),
        ];
        compact_history(&mut history);
        /* seed and original request stay verbatim even in short
         * histories */
        assert_eq!(history[0]["content"], "S");
        assert_eq!(history[1]["content"], "U");
        let content = history[2]["content"].as_str().unwrap();
        assert!(
            content.contains("[truncated: showing first 800 of 5000"),
            "{content}"
        );
        /* a short history is no longer a blanket exemption: only
         * seed + request are, and they were never longer than the caps */
    }

    #[test]
    fn transport_and_overflow_matchers() {
        assert!(is_transport_error("Peer disconnected"));
        assert!(is_transport_error(
            "error sending request: Connection refused (os error 10061)"
        ));
        assert!(is_transport_error("Broken pipe (os error 109)"));
        /* a slow stream is NOT a transport error: never restart it */
        assert!(!is_transport_error("request timed out"));
        assert!(!is_transport_error("llama-server error 400: too long"));
        assert!(is_context_overflow(
            "llama-server error 400: {\"error\":\"the request exceeds the available context size\"}"
        ));
        /* ureq's own Error::StatusCode Display (the rerun's dying shape
         * when a call site bypasses our status checks) */
        assert!(is_context_overflow("http status: 400"));
        assert!(!is_context_overflow("llama-server error 500: boom"));
        assert!(!is_context_overflow("http status: 502"));
        assert!(!is_context_overflow("Peer disconnected"));
    }

    #[test]
    fn stop_reason_from_chunk_reads_both_field_spellings() {
        assert_eq!(
            stop_reason_from_chunk(&json!({
                "choices": [{"text": "x", "finish_reason": "length"}]
            })),
            Some("length".to_string())
        );
        assert_eq!(
            stop_reason_from_chunk(&json!({
                "choices": [{"text": "x", "stop_reason": "eos"}]
            })),
            Some("eos".to_string())
        );
        assert_eq!(
            stop_reason_from_chunk(&json!({
                "choices": [{"text": "x", "finish_reason": null}]
            })),
            None
        );
        assert_eq!(stop_reason_from_chunk(&json!({"choices": []})), None);
    }
}
