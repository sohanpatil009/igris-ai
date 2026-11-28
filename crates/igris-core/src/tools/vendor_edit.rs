//! `edit_file` backed by the vendored MIT rust-mcp-filesystem library.
//!
//! Exact, unique-match in-place edits with a git-style diff and a dry-run
//! option. The vendored crate enforces the allowed-root sandbox.

use crate::tools::shared::required_str;
use serde_json::Value;

pub(crate) fn run_edit_file(args: &Value) -> Result<String, String> {
    let path = required_str(args, "path", "edit_file")?;
    let edits = args
        .get("edits")
        .and_then(Value::as_array)
        .ok_or("edit_file: 'edits' must be an array of {oldText,newText} objects")?;
    if edits.is_empty() {
        return Err("edit_file: 'edits' is empty".to_string());
    }
    let mut pairs = Vec::with_capacity(edits.len());
    for e in edits {
        let old = e
            .get("oldText")
            .and_then(Value::as_str)
            .ok_or("edit_file: edit missing 'oldText'")?;
        let new = e
            .get("newText")
            .and_then(Value::as_str)
            .ok_or("edit_file: edit missing 'newText'")?;
        if old.is_empty() {
            return Err("edit_file: 'oldText' must not be empty".to_string());
        }
        pairs.push((old.to_string(), new.to_string()));
    }
    let dry_run = args
        .get("dryRun")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let root = crate::paths::asset_root()
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    igris_vendor::edit_file(&root, path, &pairs, dry_run)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn edit_file_validates_before_any_filesystem_call() {
        assert!(run_edit_file(&json!({})).is_err());
        assert!(run_edit_file(&json!({"path":"x.txt"})).is_err());
        assert!(run_edit_file(&json!({"path":"x.txt","edits":[]})).is_err());
        assert!(run_edit_file(&json!({"path":"x.txt","edits":[{"oldText":""}]})).is_err());
    }
}
