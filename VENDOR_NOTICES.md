# Vendored third-party code — licenses and attribution

These sources are copied into `vendor/` and linked into the single IGRIS
executable. Their own licenses and copyright notices remain in each folder.

| Path | Upstream | License | Used as |
|---|---|---|---|
| `vendor/browser-rs-mcp` | github.com/maestrojeong/browser-rs-mcp | Apache-2.0 | browser tool library (phase 2+) |
| `vendor/d3sk-mcp` | github.com/tonrakun/d3sk-mcp | MIT | desktop/browser tool library (phase 2+) |
| `vendor/sys-mcp` | github.com/devstroop/sys-mcp | MIT | UIA/OCR/window/input/clipboard library |
| `vendor/sys-mcp/rustautogui` | github.com/DavorMar/rustautogui | MIT | GUI automation dependency of sys-mcp |
| `vendor/rust-mcp-filesystem` | github.com/rust-mcp-stack/rust-mcp-filesystem | MIT | filesystem tools incl. `edit_file` |

Not vendored (no license file in their repositories; run only as external
binaries from `assets/mcp/`):

- `winvision-mcp.exe` (upstream: USBc388/winvision-mcp)
- `filesystem-mcp.exe` (upstream: gomcpgo/filesys, Go)

When code from these projects is modified locally, mark the change in the
file header and keep the upstream license notice intact.
