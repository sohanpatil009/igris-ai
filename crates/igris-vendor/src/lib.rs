//! Bridge to vendored, licensed Rust tool libraries.
//!
//! Phase 1 of the single-exe refactor: link the libraries into the workspace
//! and prove they compile together. No tool dispatch is migrated yet - IGRIS
//! still uses its own 48 in-process tools until each migrated tool is
//! benchmarked against the original.
//!
//! Sources and licenses (see `VENDOR_NOTICES.md` at the workspace root):
//! - `vendor/sys-mcp` — MIT — `devstroop/sys-mcp`
//! - `vendor/rust-mcp-filesystem` — MIT — `rust-mcp-stack/rust-mcp-filesystem`

use std::path::Path;

/// Names of the vendored libraries linked into this build.
pub const VENDORED_LIBRARIES: &[&str] = &["sys-mcp", "rust-mcp-filesystem"];

/// Exact, unique in-place text replacement using the vendored MIT filesystem
/// crate. Returns its git-style diff. `dry_run` previews without writing.
/// The path is validated against `allowed_root` by the crate itself.
pub fn edit_file(
    allowed_root: &Path,
    path: &str,
    edits: &[(String, String)],
    dry_run: bool,
) -> Result<String, String> {
    use rust_mcp_filesystem::fs_service::FileSystemService;
    use rust_mcp_filesystem::tools::{EditFile, EditOperation};

    let root = allowed_root
        .to_string_lossy()
        .trim_end_matches(['/', '\\'])
        .to_string();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("vendor runtime: {e}"))?;
    rt.block_on(async {
        let svc = FileSystemService::try_new(&[root])
            .map_err(|e| format!("filesystem service: {e}"))?;
        let ops: Vec<EditOperation> = edits
            .iter()
            .map(|(old, new)| EditOperation {
                old_text: old.clone(),
                new_text: new.clone(),
            })
            .collect();
        let result = EditFile::run_tool(
            EditFile {
                path: path.to_string(),
                edits: ops,
                dry_run: Some(dry_run),
                replace_all: Some(false),
            },
            &svc,
        )
        .await
        .map_err(|e| format!("edit_file: {e}"))?;
        let v = serde_json::to_value(&result).map_err(|e| e.to_string())?;
        if v["isError"].as_bool() == Some(true) {
            let msg = v["content"][0]["text"].as_str().unwrap_or("edit_file failed");
            return Err(msg.to_string());
        }
        let mut parts: Vec<String> = v["content"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|c| c["text"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if parts.is_empty() {
            parts.push("edit_file applied (no diff returned)".to_string());
        }
        Ok(parts.join("\n"))
    })
}

/// Same as `uia_click`, but scoped to the window whose title contains
/// `window_hint`. Without a window id UIA only searches the foreground window,
/// which is often the agent's own terminal.
pub fn uia_click_in(window_hint: &str, query: &str) -> Result<String, String> {
    use sys_mcp::gui::backend::local::LocalBackend;
    use sys_mcp::gui::types::{AccessibilityQuery, MouseButton};
    use sys_mcp::gui::GuiClient;

    if query.trim().is_empty() {
        return Err("uia_click: empty query".to_string());
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("vendor runtime: {e}"))?;
    rt.block_on(async {
        let client = GuiClient::new(LocalBackend::new(false).map_err(|e| format!("gui backend: {e}"))?);
        let hint = window_hint.to_ascii_lowercase();
        let window = client
            .list_windows()
            .await
            .map_err(|e| format!("window list: {e}"))?
            .into_iter()
            .find(|w| w.title.to_ascii_lowercase().contains(&hint))
            .ok_or_else(|| format!("no window title contains '{window_hint}'"))?;
        let nodes = client
            .find_ui_elements(AccessibilityQuery {
                name: Some(query.to_string()),
                role: None,
                window_id: Some(window.id),
                max_depth: Some(10),
            })
            .await
            .map_err(|e| format!("UIA search: {e}"))?;
        let node = nodes
            .into_iter()
            .find(|n| n.cx.is_some() && n.cy.is_some())
            .ok_or_else(|| format!("no visible UI element named '{query}' in '{}'", window.title))?;
        let name = node.name.clone().unwrap_or_else(|| query.to_string());
        if node.actions.iter().any(|a| a == "invoke") {
            client
                .invoke_element_action(&node.id, "invoke", None)
                .await
                .map_err(|e| format!("UIA invoke: {e}"))?;
            Ok(format!("UIA invoked '{name}' in '{}' by element id", window.title))
        } else {
            let (x, y) = (node.cx.unwrap() as u32, node.cy.unwrap() as u32);
            client
                .click(x, y, MouseButton::Left)
                .await
                .map_err(|e| format!("UIA click: {e}"))?;
            Ok(format!("UIA clicked '{name}' at ({x},{y}) in '{}'", window.title))
        }
    })
}

/// Find a visible UI element by name through Windows UI Automation and
/// activate it. Uses sys-mcp's local backend directly (no MCP hop, no
/// screenshot, no Mirage inference). Returns a short description of what was
/// activated so the LLM can verify the action.
pub fn uia_click(query: &str) -> Result<String, String> {
    use sys_mcp::gui::backend::local::LocalBackend;
    use sys_mcp::gui::types::{AccessibilityQuery, MouseButton};
    use sys_mcp::gui::GuiClient;

    if query.trim().is_empty() {
        return Err("uia_click: empty query".to_string());
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("vendor runtime: {e}"))?;
    rt.block_on(async {
        let backend = LocalBackend::new(false).map_err(|e| format!("gui backend: {e}"))?;
        let client = GuiClient::new(backend);
        let nodes = client
            .find_ui_elements(AccessibilityQuery {
                name: Some(query.to_string()),
                role: None,
                window_id: None,
                max_depth: Some(10),
            })
            .await
            .map_err(|e| format!("UIA search: {e}"))?;
        let node = nodes
            .into_iter()
            .find(|n| n.cx.is_some() && n.cy.is_some())
            .ok_or_else(|| format!("no visible UI element named '{query}'"))?;
        let name = node.name.clone().unwrap_or_else(|| query.to_string());
        if node.actions.iter().any(|a| a == "invoke") {
            client
                .invoke_element_action(&node.id, "invoke", None)
                .await
                .map_err(|e| format!("UIA invoke: {e}"))?;
            Ok(format!("UIA invoked '{name}' by element id"))
        } else {
            let (x, y) = (node.cx.unwrap() as u32, node.cy.unwrap() as u32);
            client
                .click(x, y, MouseButton::Left)
                .await
                .map_err(|e| format!("UIA click: {e}"))?;
            Ok(format!("UIA clicked '{name}' at ({x},{y})"))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendored_libraries_are_linked() {
        assert_eq!(VENDORED_LIBRARIES.len(), 2);
    }
}
