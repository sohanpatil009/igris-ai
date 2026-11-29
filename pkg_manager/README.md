# IGRIS package manager

One-command provisioning for everything IGRIS needs **except Qwen**.

```powershell
powershell -ExecutionPolicy Bypass -File .\pkg_manager\install.ps1
```

What it installs (each step skips files that are already present with the
expected size):

| Component | Destination | Source |
|---|---|---|
| Moonshine `small-streaming` + `medium-streaming` | `assets/stt/` | resolved by `moonshine-rs` native manifest |
| piper runtime (`piper.exe`, espeak-ng, ONNX Runtime) | `assets/piper/` | rhasspy/piper `2023.11.14-2` Windows release |
| piper voices `en_US-libritts_r-medium`, `en_US-amy-low` | `assets/tts/` | rhasspy/piper-voices v1.0.0 |
| LFM3-1.7B Q4_K_M + LFM license | `assets/llama-cpp/models/` | `LiquidAI/LFM3-1.7B-GGUF`, SHA256 verified |
| llama.cpp b12359 Vulkan + CPU runtimes | `assets/llama-cpp/{vulkan,cpu}/` | ggml-org/llama.cpp release |

`Qwen3.5-4B` is deliberately skipped.

The Moonshine downloader is a small Rust crate in this folder
(`cargo run --release -p igris-pkg`) so the model URLs come from the same
native manifest the runtime uses. Add `-ForceLlama` to `install.ps1` to
re-download the llama.cpp binaries.

Licensing: LFM3 uses LFM Open License v1.0 (commercial use capped at USD 10M
annual revenue); its license text is saved beside the GGUF. See
`THIRD_PARTY_NOTICES.md` for bundled MCP binary licenses.
