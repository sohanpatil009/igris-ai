# Third-party notices

## Bundled MCP server binaries

These executables are shipped in `assets/mcp/` and communicate with IGRIS
over stdio JSON-RPC.

| Binary | Upstream | License |
|---|---|---|
| `browser-rs.exe` | browser-rs-mcp | Apache License 2.0 |
| `d3sk-mcp.exe` | d3sk-mcp | MIT License |
| `sys-mcp.exe` | sys-mcp | MIT License |

The MIT and Apache-2.0 licenses permit redistribution provided the copyright
and license notices are preserved. The upstream repositories should be
consulted for their full license texts and copyright holders before a
commercial release.

## Not bundled / external only

- `filesystem-mcp.exe` (Go) — no verified redistribution license; do not ship.
- `winvision-mcp.exe` — no verified redistribution license; do not ship.
- `LFM3-1.7B-Q4_K_M.gguf` — downloaded at first run from
  `LiquidAI/LFM3-1.7B-GGUF`, licensed under **LFM Open License v1.0**.
  Commercial use is limited to organizations below USD 10M annual revenue.
  The license text is saved to `assets/llama-cpp/models/LFM3-LICENSE.txt` by
  `scripts/download_lfm3.ps1`; include it in any distribution.
- `qwen3-5-4B-Q4_K_M.gguf` — optional model, provisioned separately.
- Moonshine STT models, piper runtime/voices and llama.cpp runtime binaries
  are provisioned locally under `assets/` and are not part of this repository.
