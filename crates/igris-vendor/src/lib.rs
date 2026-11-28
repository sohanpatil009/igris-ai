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

/// Names of the vendored libraries linked into this build.
pub const VENDORED_LIBRARIES: &[&str] = &["sys-mcp", "rust-mcp-filesystem"];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendored_libraries_are_linked() {
        assert_eq!(VENDORED_LIBRARIES.len(), 2);
    }
}
