//! Dynamic tool registry — the runtime list of tools the LLM may call.
//!
//! The registry is the product; individual tools are its tenants (plan
//! §3.3). Tenants are registered in code by [`seed_registry`]:
//!
//! v1 (2026-11-13):
//! - `get_time`  — current local date/time (read-only)
//! - `calculate` — arithmetic, ported from ZeroClaw's
//!   `zeroclaw-tools/src/calculator.rs` (v1 keeps its 13 most
//!   voice-relevant functions of upstream's 25; extend the enum + match
//!   arm when a use case needs more)
//! - `open_app`  — launch one of a hard allowlist of desktop apps through
//!   `std::process::Command`; no shell, no arbitrary paths (gated)
//!
//! v1.1 batch 1 (2026-11-14) — system & files:
//! - `file_search`   — case-insensitive file-name search under the common
//!   user folders (or an explicit root); read-only, depth/entry/time-capped
//! - `read_file`     — read a text file, truncated to a small output
//!   budget (read-only)
//! - `create_folder` — mkdir -p equivalent under an explicit path
//! - `open_url`      — open http/https URLs in the default browser via
//!   `ShellExecuteW` (scheme allowlist, no shell)
//! - `media_key`     — global media key press (play/next/prev/stop) via
//!   `keybd_event`; hits whatever app owns the media session
//!
//! v1.1 batch 2 (2026-11-14) — system state:
//! - `sys_stats`  — CPU / RAM / system-drive / battery / uptime snapshot
//!   (read-only; CPU is sampled over ~150 ms inside the call)
//! - `set_volume` — master output volume 0-100 through the audio endpoint
//!   COM API (`IAudioEndpointVolume`), read back after setting
//! - `screenshot` — primary-screen capture to a PNG (GDI `BitBlt` into a
//!   32-bpp DIB section), optional viewer launch via `ShellExecuteW`
//!
//! v1.1 `tools.toml` (2026-11-14) — config-defined tools:
//! `[[tool]]` entries in `%APPDATA%\igris\tools.toml` extend the registry
//! without recompiling. Each tenant has either a URL template (opened in
//! the default browser, http/https only, substituted values
//! percent-encoded) or an argv command template (executed directly via
//! `std::process::Command` — no shell, so argument values can never be
//! re-interpreted as syntax). `{placeholder}`s must map to properties the
//! tool's own schema declares. The file is the user's own trust domain,
//! but a broken file is reported on stderr and ignored — bad config
//! never bricks the assistant. Loaded once at CLI startup
//! ([`load_config_tools`]) and folded into the registry at first use;
//! `registry()` itself stays seed-only so tests that build a registry
//! remain hermetic no matter what sits in the user's config.
//!
//! v1.2 (2026-11-14) — persistent memory (goal.md §7): `memory_save`,
//! `memory_recall`, `create_note`, `activity_log`, `reminder_set` over the
//! file-backed store in [`crate::memory`] (hybrid design: our own sync
//! store + vendored mem0-rust similarity kernels — see that module's doc).
//! Everything lives in `%APPDATA%\igris\memory.json` and survives restart.
//!
//! v2 (2026-11-14) — dev & browser (goal.md §4/§5/§6):
//! - `run_command`     — curated program+subcommand allowlist (cargo dev
//!   subcommands + read-only git), no shell; bare `cargo run` becomes
//!   build-then-launch so the app stays alive after the reply
//! - `list_dir`        — bounded directory listing (folders first, sizes)
//! - `content_search`  — substring grep over text files with line numbers
//!   (breadth-first walk, binary sniff, skips dependency trees AND nested
//!   git clones, time/file budget)
//! - `web_fetch`       — size-capped page reader (HTML → readable text,
//!   JSON passthrough); loopback/private literal hosts refused
//! - `download_file`   — streamed save into Downloads only (the fixed
//!   writable path), 200 MB cap, HTML-page guard
//! - `web_search`      — DuckDuckGo "lite" HTML backend (no API key;
//!   user decision 2026-11-14), redirect unwrapping + entity decode
//!
//! Dev/network tools declare longer time budgets than the 5 s voice
//! default through `tool_budget` (one auditable table).
//!
//! v2.5 (2026-11-15) — gated actions: destructive tools (close_app,
//! delete_file, shutdown, power_mode) carry `gated: true` plus a `plan`
//! validator. Their first call only validates + arms a pending (see
//! [`crate::gating`]) and announces the action; a confirmed re-call in a
//! later turn executes. Config-defined tools are always ungated and may
//! not shadow a gated built-in name (see
//! `Registry::register_ungated_guarded`).
//!
//! v3 (2026-11-16) — recycle bin (U1 real-world follow-up): `recycle_bin`
//! (ungated, read-only indexed listing) and `empty_recycle_bin` (gated
//! permanent removal — `action=delete` with 1-based indices from the
//! listing, or `action=empty` for everything). Entries are the bin's own
//! `$I`/`$R` metadata pairs, walked with plain `std::fs` over every
//! drive's `$Recycle.Bin`; invisible `$I` remnants are swept by
//! `action=empty`, unindexed files in the bin folders are counted in
//! readbacks and never touched.
//!
//! P3 item 9 (2026-11-17) — `github_repo_info`: repository facts
//! (stars, license, latest release, ...) straight from the GitHub API,
//! so framework/library comparison and version questions get
//! deterministic structured data instead of web rounds. The task-class
//! budget machinery around it lives in `crate::budget` and
//! `crate::llm`'s agent loop.
//!
//! Dynamism ladder: v1 code-registered → v1.1 `tools.toml` config-defined
//! tools (name/desc/schema + allowlisted command template, no recompile —
//! `register` replaces a same-name tenant to make overrides possible) → v3
//! MCP/WASM servers (ZeroClaw's `zeroclaw-plugins` pattern).
//!
//! Security policy (voice use): no arbitrary shell execution (ZeroClaw's
//! `shell` tool is deliberately not ported); the `open_app` allowlist is a
//! fixed table; `open_url` accepts only http/https so protocol handlers
//! cannot be abused to launch local programs; the file tools are read-only
//! apart from `create_folder` (file writing waits for v2.5's gated
//! actions); every dispatch runs on a worker thread with a timeout, so a
//! hung tool returns an error result instead of deadlocking
//! the voice loop; dispatches are sequential by construction (the caller
//! runs them one at a time between turns).
//!
//! Results are plain `Result<String, String>`: the string is what the model
//! sees inside the tool_result envelope when Phase 4 wires the loop.


mod registry;
mod shared;
#[cfg(test)]
mod testkit;

pub use registry::{DispatchPhase, Registry, ToolDef};
/// Re-export for llm.rs's history compaction.
pub(crate) use shared::truncate_chars;

use serde_json::{Value, json};
use std::sync::{Arc, LazyLock, Mutex};

/// Kept as a no-op so the CLI/old examples still compile. Config-defined
/// tools are gone: this build registers MCP tools only.
pub fn config_tools_path() -> Option<std::path::PathBuf> { None }
pub fn load_config_tools() -> usize { 0 }

/// v1 seed tenants (open decisions 2/3 of 2026-11-13). Later steps swap in
/// the dynamism ladder without touching the call sites.
pub fn seed_registry() -> Registry {
    /* MCP-only build: no in-process tool tenants. Every advertised
     * tool comes from the MCP servers via register_mcp_tools(). */
    Registry::new()
}

/// The process-wide registry, seeded once on first use. Both prompt surfaces
/// (the voice history seed in assist.rs and `chat` in llm.rs) and the Phase 4
/// turn loop share this instance, so the specs advertised in the prompt and
/// the executable tools can never drift apart. Config-defined tools staged
/// by `load_config_tools()` before this first use are folded in here
/// (tests never call the loader, so test registries stay hermetic).
/// Find the first Play button ref in a browser-rs accessibility snapshot.
fn play_button_ref(snapshot: &str) -> Option<String> {
    for (i, _) in snapshot.match_indices("[ref=") {
        let line = snapshot[..i].rsplit('\n').next().unwrap_or("");
        if line.contains("button \"Play\"") {
            let rest = &snapshot[i + 5..];
            let end = rest.find(']')?;
            return Some(rest[..end].trim().to_string());
        }
    }
    None
}

/// Short "use this when" prefix for the tools the small models confuse.
/// These are still ordinary MCP tools — only their advertised text changes.
fn mcp_tool_hint(server: &str, name: &str) -> &'static str {
    match (server, name) {
        ("d3sk-mcp", "app_launch") =>
            "USE THIS to open a LOCAL app: pass a FULL PATH for Chrome (the mcp_open_app helper resolves it); bare 'chrome' returns E500. 'notepad' works bare. ",
        ("d3sk-mcp", "key_press") =>
            "Shortcuts only, e.g. keys=['ctrl','c'] or ['f5']. d3sk does NOT support media keys; for pause/play/skip use mcp_sys_mcp_keyboard_press. ",
        ("d3sk-mcp", "shell") =>
            "USE THIS to run ONE shell command: cmd='Get-Date' for the current time; cmd='powershell -Command 2+2' for arithmetic. Not for opening apps. ",
        ("d3sk-mcp", "navigate") =>
            "USE THIS to open an exact URL in a browser session: pass url only. ",
        ("d3sk-mcp", "file_delete") =>
            "USE THIS to delete a file: pass a FULL ABSOLUTE path. Same for sys fs_delete. ",
        ("sys-mcp", "keyboard_press") =>
            "Media controls: argument is `key` (a SINGLE string, NOT `keys`). Example: {\"key\":\"PlayPause\"} pauses/plays; `nexttrack` skips, `prevtrack`, `VolumeUp`. MediaPlayPause is NOT supported. ",
        ("sys-mcp", "shell_exec") =>
            "USE THIS to run ONE shell command: command='Get-Date' for the time, or 'powershell -Command 2+2' for arithmetic. Not for opening apps. ",
        ("sys-mcp", "process_start") =>
            "USE THIS to start a local program: command='notepad'. ",
        ("sys-mcp", "screen_capture") =>
            "MUST use this whenever the user says screenshot / capture the screen. Call it; never claim a screenshot without a successful tool result. Do NOT use screen_read (that is OCR text). ",
        ("sys-mcp", "system_stats") =>
            "USE THIS for RAM/CPU/disk usage questions. ",
        ("sys-mcp", "system_info") =>
            "USE THIS first to learn OS/screen capabilities. ",
        ("sys-mcp", "screen_read") =>
            "USE THIS only to READ text on screen (OCR), never to take a screenshot. Omit x/y/width/height to scan the whole screen. ",
        ("filesystem-mcp", "list_directory") =>
            "USE THIS to list a folder or find a file by name: pass `path` ONLY and read the returned listing yourself. Do NOT set pattern/max_depth/max_results — those filter the listing and can make it empty. ",
        ("filesystem-mcp", "search_in_files") =>
            "USE THIS to find text/code inside files: pass path and pattern. ",
        ("filesystem-mcp", "read_file") =>
            "USE THIS to read a text file: pass a FULL ABSOLUTE path. ",
        ("filesystem-mcp", "insert_before_regex") | ("filesystem-mcp", "insert_after_regex")
        | ("filesystem-mcp", "replace_in_file") | ("filesystem-mcp", "append_to_file")
        | ("filesystem-mcp", "prepend_to_file") | ("filesystem-mcp", "write_file") =>
            "Pass a FULL ABSOLUTE path (never a bare filename) plus the content/pattern. ",
        ("browser-rs", "browser_navigate") | ("browser-rs", "browser_new_page") =>
            "USE THIS to open an exact URL in a browser tab: pass url only. Never invent or guess a URL. ",
        ("browser-rs", "browser_click") | ("browser-rs", "browser_snapshot") =>
            "WORKFLOW: call browser_new_page or browser_navigate (omit `page`) first to get a page id like 'p1'; then browser_snapshot(page='p1') for refs; then browser_click(page='p1', ref/selector). Never pass a URL as `page`. ",
        ("browser-rs", "browser_fill_form") | ("browser-rs", "browser_highlight")
        | ("browser-rs", "browser_hover") | ("browser-rs", "browser_pointer")
        | ("browser-rs", "browser_select_option") | ("browser-rs", "browser_type") =>
            "Ref must come from the LATEST browser_snapshot (re-snapshot if stale), or pass a CSS selector. ",
        _ => "",
    }
}

/// Remove Chrome's startup about:blank tabs with the precise UIA Close
/// button on each tab (no focus stealing, no keyboard/tab-order guessing).
/// browser-rs uses an ephemeral Chrome that can restore several blank tabs
/// after an unclean shutdown, so repeat until none remain.
fn close_chrome_blank_tab(window_query: &str) {
    let found = match crate::mcp::call_tool(
        "sys-mcp", "window_find", json!({"query": window_query}),
    ) {
        Ok(v) => v,
        Err(_) => return,
    };
    let windows: Value = match serde_json::from_str(found.trim()) {
        Ok(v) => v,
        Err(_) => return,
    };
    let Some(id) = windows[0]["id"].as_u64() else { return };
    for _ in 0..4 {
        let text = match crate::mcp::call_tool(
            "sys-mcp", "accessibility_find",
            json!({"query": "about:blank", "window_id": id}),
        ) {
            Ok(v) => v,
            Err(_) => return,
        };
        let Some(pos) = text.find('[') else { return };
        let tabs: Value = match serde_json::from_str(&text[pos..]) {
            Ok(v) => v,
            Err(_) => return,
        };
        let mut closed = false;
        if let Some(list) = tabs.as_array() {
            for tab in list {
                let name = tab["name"].as_str().unwrap_or("");
                if !name.contains("about:blank") { continue }
                if let Some(children) = tab["children"].as_array() {
                    if let Some(btn) = children.iter().find(|c| c["name"].as_str() == Some("Close")) {
                        let btn_id = btn["id"].as_str().unwrap_or("");
                        if crate::mcp::call_tool(
                            "sys-mcp", "accessibility_action",
                            json!({"action": "invoke", "element_id": btn_id}),
                        ).is_ok() {
                            closed = true;
                            break;
                        }
                    }
                }
            }
        }
        if !closed { return }
        std::thread::sleep(std::time::Duration::from_millis(120));
    }
}

/* ---- Just-in-time tool context (Anthropic tool-search / Cloudflare
 * Code Mode pattern, adapted to a local 2B/4B model and a custom grammar).
 * All 198 MCP definitions stay in this catalog outside the prompt; only a
 * small focused set is advertised. tool_search discovers more on demand. */
static TOOL_CATALOG: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
static DISCOVERED: Mutex<Vec<String>> = Mutex::new(Vec::new());
static FOCUS: Mutex<String> = Mutex::new(String::new());
static TURN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static RECYCLE_ARMED_TURN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Reset per-turn discovery state. Called at the start of every agent turn.
pub fn begin_turn(user_text: &str) {
    if let Ok(mut f) = FOCUS.lock() { *f = user_text.to_ascii_lowercase(); }
    if let Ok(mut d) = DISCOVERED.lock() { d.clear(); }
    TURN.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

fn remember_tool(name: &str, full_description: &str) {
    if let Ok(mut c) = TOOL_CATALOG.lock() {
        c.push((name.to_string(), full_description.to_string()));
    }
}

fn discover(names: &[String]) {
    if let Ok(mut d) = DISCOVERED.lock() {
        for n in names {
            if !d.contains(n) { d.push(n.clone()); }
        }
    }
}

/// Tools advertised without a search round-trip. Kept deliberately short:
/// these cover the common voice tasks and the two "meta" tools.
const ALWAYS_ON: &[&str] = &[
    "tool_search", "mcp_batch", "mcp_app_open_close", "mcp_app_close", "mcp_open_app",
    "mcp_browser_inspect",
    "mcp_browser_play_video", "mcp_d3sk_mcp_app_launch",
    "mcp_filesystem_mcp_list_directory", "mcp_filesystem_mcp_read_file",
    "mcp_sys_mcp_system_info", "mcp_sys_mcp_shell_exec",
    "mcp_sys_mcp_keyboard_press", "mcp_sys_mcp_screen_capture",
];

/// Focused spec set for the current turn: always-on tools, tools discovered
/// by tool_search, plus a small category-filtered slice based on the user's
/// utterance. This is what goes into the prompt AND the sampling grammar.
pub fn prompt_specs() -> Vec<crate::llm::ToolSpec> {
    let focus = FOCUS.lock().map(|g| g.clone()).unwrap_or_default();
    let discovered = DISCOVERED.lock().map(|g| g.clone()).unwrap_or_default();
    let mut chosen: std::collections::HashSet<String> =
        ALWAYS_ON.iter().map(|s| s.to_string()).collect();
    for n in &discovered { chosen.insert(n.clone()); }

    let groups: &[(&str, &[&str])] = &[
        ("browser|web|url|http|site|youtube|video|page|tab|search online", &[
            "mcp_browser_rs_browser_navigate", "mcp_browser_rs_browser_new_page",
            "mcp_browser_rs_browser_snapshot", "mcp_browser_rs_browser_click",
            "mcp_browser_rs_browser_get_visible_text", "mcp_browser_rs_browser_read",
            "mcp_browser_rs_browser_take_screenshot",
        ]),
        ("file|folder|read|write|save|directory|path|pdf|document", &[
            "mcp_filesystem_mcp_write_file", "mcp_filesystem_mcp_search_in_files",
            "mcp_filesystem_mcp_create_directory", "mcp_filesystem_mcp_list_allowed_directories",
            "mcp_filesystem_mcp_get_file_info",
            "mcp_d3sk_mcp_file_delete", "mcp_sys_mcp_fs_delete",
        ]),
        ("screenshot|capture screen|image of screen|screen grab", &[
            "mcp_sys_mcp_screen_capture", "mcp_sys_mcp_screen_capture_region",
            "mcp_sys_mcp_screen_size",
        ]),
        ("read screen|screen text|ocr|what is on screen", &[
            "mcp_sys_mcp_screen_read", "mcp_sys_mcp_screen_find_text",
        ]),
        ("ram|cpu|disk|window|process|monitor|info|wifi|network", &[
            "mcp_sys_mcp_system_stats", "mcp_sys_mcp_window_list",
            "mcp_sys_mcp_process_list", "mcp_sys_mcp_network_info",
            "mcp_sys_mcp_network_connections",
        ]),
        ("open|launch|app|close|notepad|chrome|program", &[
            "mcp_d3sk_mcp_app_list", "mcp_d3sk_mcp_app_focus",
            "mcp_d3sk_mcp_app_close", "mcp_sys_mcp_process_start",
        ]),
        ("pause|play|skip|music|song|volume|mute|next track", &[
            "mcp_sys_mcp_keyboard_press", "mcp_sys_mcp_set_volume",
        ]),
        ("clipboard|copy|paste", &[
            "mcp_sys_mcp_clipboard_get", "mcp_sys_mcp_clipboard_set",
        ]),
    ];
    for (keywords, names) in groups {
        if keywords.split('|').any(|k| focus.contains(k)) {
            for n in *names { chosen.insert(n.to_string()); }
        }
    }

    let mut specs: Vec<crate::llm::ToolSpec> = registry()
        .specs()
        .into_iter()
        .filter(|s| chosen.contains(&s.name))
        .collect();
    specs.sort_by(|a, b| a.name.cmp(&b.name));
    specs
}

/// Run a PowerShell command through d3sk's working shell tool and return
/// just stdout (the MCP result is a JSON {stdout,stderr,exit_code} string).
fn shell_stdout(cmd: &str) -> Result<String, String> {
    let raw = crate::mcp::call_tool("d3sk-mcp", "shell", json!({"cmd": cmd}))?;
    if let Ok(v) = serde_json::from_str::<Value>(&raw) {
        if v["exit_code"].as_i64().unwrap_or(0) != 0 {
            let e = v["stderr"].as_str().unwrap_or("shell failed");
            return Err(e.to_string());
        }
        return Ok(v["stdout"].as_str().unwrap_or("").to_string());
    }
    Ok(raw)
}

/// Register tools discovered from the MCP exes in `assets/mcp/`. Skipped in
/// tests (and with MOON_MCP_SKIP=1) so unit tests stay hermetic and work on
/// machines without the provisioned binaries.
fn register_mcp_tools(r: &mut Registry) {
    /* Servers can expose the same capability (clipboard_get in d3sk and
     * sys-mcp, browser_click in both browser servers, file reads in two).
     * Register in priority order and keep the FIRST tool with a given name,
     * so IGRIS advertises one authoritative tool per capability. */
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for server in ["browser-rs", "sys-mcp", "filesystem-mcp", "d3sk-mcp"] {
        match crate::mcp::connect_server(server) {
            Ok(tools) => {
                for t in tools {
                    if !seen.insert(t.name.clone()) {
                        continue; // duplicate capability from a lower-priority server
                    }
                    let name = format!("mcp_{}_{}", server.replace('-', "_"), t.name);
                    let srv = server.to_string();
                    let tool = t.name.clone();
                    let hint = mcp_tool_hint(server, &t.name);
                    remember_tool(&name, &t.description);
                    r.register(ToolDef {
                        name,
                        desc: format!("[MCP {srv}] {hint}"),
                        schema: t.schema,
                        gated: false,
                        plan: None,
                        run: Arc::new(move |args: &Value| {
                            /* The small models often emit d3sk's `keys` array
                             * for sys-mcp's `key` argument, and use made-up
                             * media names. Normalize both before dispatch. */
                            if srv == "sys-mcp" && tool == "keyboard_press" && args["key"].is_null() {
                                let raw = args["keys"].as_array()
                                    .and_then(|a| a.first())
                                    .and_then(|v| v.as_str())
                                    .or_else(|| args["key"].as_str())
                                    .unwrap_or("");
                                let k = raw.to_ascii_lowercase();
                                let mapped = if k.contains("pause") || k.contains("play") || k.contains("media_key") {
                                    "PlayPause"
                                } else if k.contains("next") { "nexttrack" }
                                else if k.contains("prev") { "prevtrack" }
                                else if k.contains("volumeup") { "VolumeUp" }
                                else if k.contains("volumedown") { "VolumeDown" }
                                else { raw };
                                return crate::mcp::call_tool(
                                    &srv, &tool, json!({"key": mapped}),
                                );
                            }
                            /* sys-mcp's shell_exec starts PowerShell but never
                             * captures command output (only the banner comes
                             * back). Transparently use d3sk's working shell
                             * for that one tool. */
                            if srv == "sys-mcp" && tool == "shell_exec" {
                                let cmd = args["command"].as_str()
                                    .ok_or("Missing required parameter: command")?;
                                let raw = crate::mcp::call_tool(
                                    "d3sk-mcp", "shell", json!({"cmd": cmd}),
                                )?;
                                if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                                    if let Some(out) = v["stdout"].as_str() {
                                        return Ok(out.to_string());
                                    }
                                }
                                return Ok(raw);
                            }
                            crate::mcp::call_tool(&srv, &tool, args.clone())
                        }),
                    });
                }
            }
            Err(e) => eprintln!("  mcp       : {server} unavailable ({e})"),
        }
    }
    /* Client-side tool search: only names/short summaries come back; the
     * full definitions of matches are injected into the next round. */
    r.register(ToolDef {
        name: "tool_search".to_string(),
        desc: "Find tools you need. Call this FIRST when no advertised tool fits the task. \
               Pass a short natural-language query; returns up to 5 matching tool names. \
               Matched tools become available on the next round."
            .to_string(),
        schema: json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "What capability you need, e.g. 'take a screenshot of the desktop'"},
                "limit": {"type": "integer", "description": "Max matches (default 5, max 6)"}
            },
            "required": ["query"]
        }),
        gated: false,
        plan: None,
        run: Arc::new(|args: &Value| {
            let q = args["query"].as_str().ok_or("Missing required parameter: query")?;
            let limit = args["limit"].as_u64().unwrap_or(5).clamp(1, 6) as usize;
            let terms: Vec<String> = q
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .filter(|w| w.len() > 1)
                .map(|w| w.to_ascii_lowercase())
                .collect();
            let catalog = TOOL_CATALOG.lock().map_err(|e| e.to_string())?;
            let mut ranked: Vec<(usize, String, String)> = catalog
                .iter()
                .map(|(name, desc)| {
                    let n = name.to_ascii_lowercase();
                    let d = desc.to_ascii_lowercase();
                    let score = terms.iter().map(|t| {
                        let mut s = 0usize;
                        if n.contains(t) { s += 3; }
                        if d.contains(t) { s += 1; }
                        s
                    }).sum();
                    (score, name.clone(), desc.clone())
                })
                .filter(|(score, _, _)| *score > 0)
                .collect();
            ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            ranked.truncate(limit);
            if ranked.is_empty() {
                return Ok(format!("No tools matched '{q}'. Try broader keywords."));
            }
            let names: Vec<String> = ranked.iter().map(|r| r.1.clone()).collect();
            discover(&names);
            let lines: Vec<String> = ranked
                .iter()
                .map(|(_, n, d)| {
                    let summary: String = d.split('\n').next().unwrap_or("").chars().take(110).collect();
                    format!("{n} - {summary}")
                })
                .collect();
            Ok(format!("Matched tools (callable next round):\n{}", lines.join("\n")))
        }),
    });

    /* Programmatic batch: chain several MCP calls in one execution so
     * intermediate results never enter the model context. */
    r.register(ToolDef {
        name: "mcp_batch".to_string(),
        desc: "Run several tool calls in one step. Pass `steps` as an array of \
               {tool, arguments}; each result feeds the next step implicitly. \
               Returns only the final outputs. Use for multi-step chains."
            .to_string(),
        schema: json!({
            "type": "object",
            "properties": {
                "steps": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "tool": {"type": "string", "description": "Exact tool name to call"},
                            "arguments": {"type": "object", "description": "Arguments for that tool"}
                        },
                        "required": ["tool", "arguments"]
                    }
                }
            },
            "required": ["steps"]
        }),
        gated: false,
        plan: None,
        run: Arc::new(|args: &Value| {
            let steps = args["steps"].as_array().ok_or("Missing required parameter: steps")?;
            if steps.is_empty() || steps.len() > 8 {
                return Err("mcp_batch needs 1 to 8 steps".to_string());
            }
            let mut out = Vec::new();
            for step in steps {
                let tool = step["tool"].as_str().ok_or("step needs a tool name")?;
                let result = registry().dispatch(tool, &step["arguments"]);
                out.push(format!("{tool}: {}", truncate_chars(&result.unwrap_or_else(|e| e), 700)));
            }
            Ok(out.join("\n---\n"))
        }),
    });

    /* Recycle bin support via the shell: there is no MCP server tool for it.
     * Empty requires an explicit two-step confirmation. */
    r.register(ToolDef {
        name: "mcp_recycle_list".to_string(),
        desc: "List items currently in the Windows Recycle Bin."
            .to_string(),
        schema: json!({"type": "object", "properties": {}}),
        gated: false, plan: None,
        run: Arc::new(|_args: &Value| {
            let out = shell_stdout(
                "$s = New-Object -ComObject Shell.Application; $b = $s.Namespace(10); $b.Items() | ForEach-Object { $_.Name }"
            )?;
            if out.trim().is_empty() { Ok("Recycle Bin is empty.".into()) }
            else { Ok(format!("Recycle Bin items:\n{}", out.trim())) }
        }),
    });
    r.register(ToolDef {
        name: "mcp_empty_recycle_bin".to_string(),
        desc: "Permanently empty the Windows Recycle Bin. FIRST call without \
               arguments only validates and arms the action (NOT EXECUTED - \
               CONFIRMATION REQUIRED). Call again in a later turn with \
               confirm=true to actually delete the items."
            .to_string(),
        schema: json!({
            "type": "object",
            "properties": {"confirm": {"type": "boolean", "description": "Set true only after the user confirms"}}
        }),
        gated: false, plan: None,
        run: Arc::new(|args: &Value| {
            use std::sync::atomic::Ordering;
            let want = args["confirm"].as_bool().unwrap_or(false);
            if !want {
                RECYCLE_ARMED_TURN.store(TURN.load(Ordering::SeqCst), Ordering::SeqCst);
                return Ok("NOT EXECUTED - CONFIRMATION REQUIRED. This will permanently delete every item in the Windows Recycle Bin. Ask the user, then call again with confirm=true.".into());
            }
            let armed = RECYCLE_ARMED_TURN.load(Ordering::SeqCst);
            let now = TURN.load(Ordering::SeqCst);
            if armed == 0 || armed >= now {
                return Err("Not armed in an earlier turn: call once without confirm first, then repeat with confirm=true after the user replies.".into());
            }
            RECYCLE_ARMED_TURN.store(0, Ordering::SeqCst);
            let out = shell_stdout("$s = New-Object -ComObject Shell.Application; $b = $s.Namespace(10); $b.Self.InvokeVerb('empty'); 'Recycle Bin emptied'")?;
            Ok(out.trim().to_string())
        }),
    });

    /* Resolve common app names to real executables: d3sk app_launch fails
     * with E500 for bare 'chrome' but works with the full path. */
    r.register(ToolDef {
        name: "mcp_open_app".to_string(),
        desc: "Open a local app by name (chrome, notepad, brave, code). \
               Resolves the real executable path, unlike a bare app_launch."
            .to_string(),
        schema: json!({
            "type": "object",
            "properties": {"app": {"type": "string", "description": "App name: chrome, notepad, brave, code"}},
            "required": ["app"]
        }),
        gated: false, plan: None,
        run: Arc::new(|args: &Value| {
            let app = args["app"].as_str().ok_or("Missing required parameter: app")?;
            let candidates: Vec<&str> = match app.to_ascii_lowercase().as_str() {
                "chrome" => vec![
                    r"C:\Program Files\Google\Chrome\Application\chrome.exe",
                    r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
                ],
                "brave" => vec![r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe"],
                "code" | "vscode" => vec![
                    r"C:\Users\prath\AppData\Local\Programs\Microsoft VS Code\Code.exe",
                ],
                _ => vec![],
            };
            let command = candidates
                .iter()
                .find(|p| std::path::Path::new(p).exists())
                .map(|s| s.to_string())
                .unwrap_or_else(|| app.to_string());
            let out = crate::mcp::call_tool(
                "d3sk-mcp", "app_launch", json!({"command": command}),
            )?;
            Ok(format!("Launched {app} ({command}): {out}"))
        }),
    });

    /* d3sk app_close replies E404 for every PID; resolve the real window
     * PID with sys-mcp and kill it there instead. */
    r.register(ToolDef {
        name: "mcp_app_close".to_string(),
        desc: "Close a running app by name. Use for 'close Notepad', 'close \
               Chrome'. Pass `app` (e.g. 'notepad')."
            .to_string(),
        schema: json!({
            "type": "object",
            "properties": {
                "app": {"type": "string", "description": "App name to close, e.g. 'notepad'"}
            },
            "required": ["app"]
        }),
        gated: false,
        plan: None,
        run: Arc::new(|args: &Value| {
            let app = args["app"].as_str().ok_or("Missing required parameter: app")?;
            let found = crate::mcp::call_tool(
                "sys-mcp", "window_find", json!({"query": app}),
            )?;
            let pos = found.find('[').ok_or("no running window found for app")?;
            let windows: Value = serde_json::from_str(&found[pos..])
                .map_err(|e| format!("window_find parse: {e}"))?;
            let pid = windows[0]["process_id"].as_u64().ok_or("no process id")?;
            let killed = crate::mcp::call_tool(
                "sys-mcp", "process_kill", json!({"pid": pid, "confirm": true}),
            )?;
            Ok(format!("Closed {app} (pid {pid}): {killed}"))
        }),
    });

    /* Single-call open+close for the common "open X then close it" voice
     * test: two MCP RPCs without a round-trip through the model. */
    r.register(ToolDef {
        name: "mcp_app_open_close".to_string(),
        desc: "Open a local app and immediately close it in ONE step. Use for \
               'open Notepad and then close it'. Pass `app` (e.g. 'notepad')."
            .to_string(),
        schema: json!({
            "type": "object",
            "properties": {
                "app": {"type": "string", "description": "App name or exe, e.g. 'notepad'"}
            },
            "required": ["app"]
        }),
        gated: false,
        plan: None,
        run: Arc::new(|args: &Value| {
            let app = args["app"].as_str().ok_or("Missing required parameter: app")?;
            let _launched = crate::mcp::call_tool(
                "d3sk-mcp", "app_launch", json!({"command": app}),
            )?;
            /* d3sk app_launch returns a launcher PID, not the app's real PID,
             * and d3sk app_close always replies E404. Find the real window
             * and kill it through sys-mcp instead. */
            std::thread::sleep(std::time::Duration::from_millis(300));
            let found = crate::mcp::call_tool(
                "sys-mcp", "window_find", json!({"query": app}),
            )?;
            let pos = found.find('[').ok_or("no window found for app")?;
            let windows: Value = serde_json::from_str(&found[pos..])
                .map_err(|e| format!("window_find parse: {e}"))?;
            let pid = windows[0]["process_id"].as_u64().ok_or("no process id")?;
            let killed = crate::mcp::call_tool(
                "sys-mcp", "process_kill", json!({"pid": pid, "confirm": true}),
            )?;
            Ok(format!("Opened and closed {app} (pid {pid}): {killed}"))
        }),
    });

    /* One call for the common "open URL + read + screenshot" chain: browser
     * round-trips dominate latency, so collapse 3-4 rounds into one. */
    r.register(ToolDef {
        name: "mcp_browser_inspect".to_string(),
        desc: "Open an exact URL, read the page text and (optionally) capture \
               a screenshot in ONE step. Use for 'open X and read/summarize it' \
               or 'open X and take a page screenshot'. Pass `url`; set \
               `screenshot` to true when a screenshot is requested. Returns \
               page id, title/text and the screenshot path."
            .to_string(),
        schema: json!({
            "type": "object",
            "properties": {
                "url": {"type": "string", "description": "Exact URL to open"},
                "screenshot": {"type": "boolean", "description": "Also capture a page screenshot"},
                "find": {"type": "string", "description": "Text to find anywhere on the page (server-side search)"}
            },
            "required": ["url"]
        }),
        gated: false, plan: None,
        run: Arc::new(|args: &Value| {
            let url = args["url"].as_str().ok_or("Missing required parameter: url")?;
            let opened = crate::mcp::call_tool(
                "browser-rs", "browser_new_page", json!({"url": url}),
            )?;
            let page = opened.lines().next()
                .and_then(|l| l.strip_prefix("page ")).map(str::trim)
                .ok_or_else(|| format!("no page id: {opened}"))?;
            let text = crate::mcp::call_tool(
                "browser-rs", "browser_get_visible_text",
                json!({"page": page, "maxLength": 1600}),
            )?;
            let mut out = format!("page {page}\nURL {url}\nTEXT:\n{}\n",
                                  truncate_chars(&text, 1600));
            if let Ok(pages) = crate::mcp::call_tool("browser-rs", "browser_pages", json!({})) {
                out.push_str(&format!("OPEN PAGES: {}\n", truncate_chars(&pages, 300)));
            }
            if let Some(needle) = args["find"].as_str().filter(|v| !v.is_empty()) {
                match crate::mcp::call_tool(
                    "browser-rs", "browser_find",
                    json!({"page": page, "query": needle, "ignore_case": true}),
                ) {
                    Ok(matches) => out.push_str(&format!("FIND '{needle}': {}\n",
                                                         truncate_chars(&matches, 500))),
                    Err(e) => out.push_str(&format!("FIND FAILED: {e}\n")),
                }
            }
            if args["screenshot"].as_bool().unwrap_or(false) {
                match crate::mcp::call_tool(
                    "browser-rs", "browser_take_screenshot", json!({"page": page}),
                ) {
                    Ok(shot) => out.push_str(&format!("SCREENSHOT: {}\n", truncate_chars(&shot, 200))),
                    Err(e) => out.push_str(&format!("SCREENSHOT FAILED: {e}\n")),
                }
            }
            Ok(out)
        }),
    });

    /* One-call convenience over the stateful browser-rs API: open a URL and
     * optionally click an element, returning the page id for follow-ups. */
    r.register(ToolDef {
        name: "mcp_browser_play_video".to_string(),
        desc: "Open a video URL in a managed browser tab and click its Play button. \
               ONLY for playing videos in a browser. Pass `url` when the user gave \
               an exact link, or `query` only for 'play SONG/VIDEO on YouTube' \
               (e.g. 'Rehbara song youtube'); the tool finds the real video itself. \
               NEVER invent a URL. Do NOT use this tool for arithmetic, telling the \
               time, opening local apps, or general questions — it only plays browser \
               videos. Returns the page id (e.g. p1) for follow-up clicks."
            .to_string(),
        schema: json!({
            "type": "object",
            "properties": {
                "url": {"type": "string", "description": "Exact URL to open (only when the user gave one)"},
                "query": {"type": "string", "description": "ONLY for play-video requests: e.g. 'Rehbara song youtube'. Resolves the real URL via the browser."},
                "selector": {"type": "string", "description": "Optional CSS selector of the element to click after load"}
            }
        }),
        gated: false,
        plan: None,
        run: Arc::new(|args: &Value| {
            /* Reuse the search tab for the video so a play request leaves
             * ONE tab, not a DuckDuckGo tab plus a YouTube tab. */
            /* A query means "find and play": ignore any model-supplied
             * selector and use the snapshot's Play ref instead. */
            let explicit_selector = args["url"].as_str().filter(|u| !u.is_empty()).is_some();
            let selector = if explicit_selector {
                args["selector"].as_str().filter(|v| !v.is_empty()).map(str::to_string)
            } else { None };
            let mut blank_closed = false;
            let (url, reuse_page): (String, Option<String>) = match args["url"].as_str().filter(|u| !u.is_empty()) {
                Some(u) => (u.to_string(), None),
                _ => {
                    let q = args["query"].as_str().ok_or(
                        "Provide `query` (what to play) or `url` (an exact link)",
                    )?;
                    let lower = q.to_ascii_lowercase();
                    if !["youtube", "song", "video", "music", "play"].iter().any(|k| lower.contains(k)) {
                        return Err(format!(
                            "This tool only plays browser videos; cannot handle '{q}'"
                        ));
                    }
                    let search_url = format!(
                        "https://duckduckgo.com/html/?q={}+youtube", q.replace(' ', "+")
                    );
                    let search_page = crate::mcp::call_tool(
                        "browser-rs", "browser_new_page", json!({"url": search_url}),
                    )?;
                    let sp = search_page
                        .lines()
                        .next()
                        .and_then(|l| l.strip_prefix("page "))
                        .map(str::trim)
                        .ok_or_else(|| "no search page id".to_string())?
                        .to_string();
                    /* Close Chrome's about:blank now, while the search page
                     * is already the active tab — not after the whole
                     * search + navigate + click chain finishes. */
                    close_chrome_blank_tab("DuckDuckGo");
                    blank_closed = true;
                    let text = crate::mcp::call_tool(
                        "browser-rs", "browser_get_visible_text",
                        json!({"page": sp, "maxLength": 20000}),
                    )?;
                    let id = text
                        .match_indices("watch?v=")
                        .find_map(|(i, _)| {
                            let rest = &text[i + 8..];
                            let v: String = rest
                                .chars()
                                .take(11)
                                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                                .collect();
                            if v.len() == 11 { Some(v) } else { None }
                        })
                        .ok_or_else(|| format!("no YouTube video found for '{q}'"))?;
                    (format!("https://www.youtube.com/watch?v={id}"), Some(sp))
                }
            };
            let opened = match &reuse_page {
                Some(p) => crate::mcp::call_tool(
                    "browser-rs", "browser_navigate", json!({"page": p, "url": url}),
                )?,
                None => crate::mcp::call_tool(
                    "browser-rs", "browser_new_page", json!({"url": url}),
                )?,
            };
            let page = reuse_page.unwrap_or_else(|| {
                opened
                    .lines()
                    .next()
                    .and_then(|l| l.strip_prefix("page "))
                    .map(str::trim)
                    .unwrap_or("p1")
                    .to_string()
            });
            if let Some(selector) = selector.as_deref() {
                let clicked = crate::mcp::call_tool(
                    "browser-rs", "browser_click",
                    json!({"page": page, "selector": selector}),
                )?;
                Ok(format!("page {page}\n{}", truncate_chars(&clicked, 400)))
            } else {
                /* Ads and autoplay shift the DOM between snapshot and click;
                 * re-snapshot and retry with a fresh ref a few times. */
                let mut played = false;
                let mut snap = opened.clone();
                for _ in 0..3 {
                    let Some(r) = play_button_ref(&snap) else { break };
                    match crate::mcp::call_tool(
                        "browser-rs", "browser_click", json!({"page": page, "ref": r}),
                    ) {
                        Ok(_) => { played = true; break }
                        Err(e) if e.contains("fresh ref") || e.contains("occluded") => {
                            snap = crate::mcp::call_tool(
                                "browser-rs", "browser_snapshot", json!({"page": page}),
                            )?;
                        }
                        Err(e) => return Err(e),
                    }
                }
                if played {
                    if !blank_closed {
                        close_chrome_blank_tab("YouTube");
                    }
                    Ok(format!("Playing video at {url} (page {page}, clicked Play)."))
                } else {
                    let mut summary: String = opened.chars().take(600).collect();
                    summary.push_str("\n... (use browser_snapshot with this page id for element refs)");
                    Ok(summary)
                }
            }
        }),
    });
}

pub fn registry() -> &'static Registry {
    static REG: LazyLock<Registry> = LazyLock::new(|| {
        let mut r = seed_registry();
        if !cfg!(test) && std::env::var("MOON_MCP_SKIP").is_err() {
            register_mcp_tools(&mut r);
        }
        r
    });
    &REG
}
