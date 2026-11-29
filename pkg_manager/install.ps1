# IGRIS package manager - provision everything except Qwen.
#
# Downloads / verifies:
#   1. Moonshine small-streaming + medium-streaming STT models
#   2. piper.exe runtime + default/secondary voices for TTS
#   3. LFM3-1.7B Q4_K_M GGUF + LFM Open License
#   4. llama.cpp b12359 Vulkan + CPU runtimes (only if missing)
#
# Qwen3.5-4B is deliberately NOT downloaded.
#
# Usage: powershell -ExecutionPolicy Bypass -File .\pkg_manager\install.ps1
# Add -ForceLlama to re-download the llama.cpp runtimes.

param([switch]$ForceLlama)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$assets = Join-Path $root 'assets'
$sttDir = Join-Path $assets 'stt'
$ttsDir = Join-Path $assets 'tts'
$piperDir = Join-Path $assets 'piper'
$llamaDir = Join-Path $assets 'llama-cpp'

function Get-File {
  param([string]$Url, [string]$Out)
  if (Test-Path $Out) { Write-Host "  skip  $(Split-Path $Out -Leaf)"; return }
  $tmp = "$Out.part"
  Write-Host "  fetch $(Split-Path $Out -Leaf) <- $Url"
  Invoke-WebRequest -Uri $Url -OutFile $tmp -UseBasicParsing -TimeoutSec 3600
  Move-Item $tmp $Out -Force
}

New-Item -ItemType Directory -Force -Path $sttDir, $ttsDir, $piperDir, $llamaDir | Out-Null

Write-Host '== 1/4 Moonshine STT models =='
& cargo run --release --manifest-path (Join-Path $PSScriptRoot 'Cargo.toml') --quiet
if ($LASTEXITCODE -ne 0) { throw 'Moonshine STT download failed' }

Write-Host '== 2/4 piper TTS runtime + voices =='
$piperExe = Join-Path $piperDir 'piper.exe'
if (-not (Test-Path $piperExe)) {
  $zip = Join-Path $env:TEMP 'igris-piper-windows.zip'
  $extract = Join-Path $env:TEMP 'igris-piper-windows'
  Get-File -Url 'https://github.com/rhasspy/piper/releases/download/2023.11.14-2/piper_windows_amd64.zip' -Out $zip
  if (Test-Path $extract) { Remove-Item $extract -Recurse -Force }
  Expand-Archive -Path $zip -DestinationPath $extract -Force
  $found = Get-ChildItem $extract -Recurse -Filter 'piper.exe' | Select-Object -First 1
  if (-not $found) { throw 'piper.exe not found in release zip' }
  Copy-Item (Join-Path $found.DirectoryName '*') -Destination $piperDir -Force -Recurse
} else { Write-Host '  skip  piper runtime' }

$voicesBase = 'https://huggingface.co/rhasspy/piper-voices/resolve/v1.0.0'
$voices = @(
  @{ name = 'en_US-libritts_r-medium'; path = 'en/en_US/libritts_r/medium/en_US-libritts_r-medium' },
  @{ name = 'en_US-amy-low';           path = 'en/en_US/amy/low/en_US-amy-low' }
)
foreach ($v in $voices) {
  Get-File -Url "$voicesBase/$($v.path).onnx"     -Out (Join-Path $ttsDir "$($v.name).onnx")
  Get-File -Url "$voicesBase/$($v.path).onnx.json" -Out (Join-Path $ttsDir "$($v.name).onnx.json")
}

Write-Host '== 3/4 LFM3-1.7B GGUF =='
& (Join-Path $root 'scripts/download_lfm3.ps1')
if ($LASTEXITCODE -ne 0) { throw 'LFM3 download failed' }

Write-Host '== 4/4 llama.cpp runtimes (b12359) =='
$need = $ForceLlama
foreach ($backend in @('vulkan', 'cpu')) {
  if (-not (Test-Path (Join-Path $llamaDir "$backend/llama-server.exe"))) { $need = $true }
}
if ($need) {
  $tag = 'b12359'
  $work = Join-Path $env:TEMP "igris-llama-pkg-$tag"
  New-Item -ItemType Directory -Force -Path $work | Out-Null
  foreach ($backend in @('vulkan', 'cpu')) {
    $zip = Join-Path $work "$backend.zip"
    $out = Join-Path $work $backend
    Get-File -Url "https://github.com/ggml-org/llama.cpp/releases/download/$tag/llama-$tag-bin-win-$backend-x64.zip" -Out $zip
    New-Item -ItemType Directory -Force -Path $out | Out-Null
    Expand-Archive -Path $zip -DestinationPath $out -Force
    Copy-Item (Join-Path $out '*') -Destination (Join-Path $llamaDir $backend) -Force -Recurse
  }
} else { Write-Host '  skip  llama.cpp runtimes already present' }

Write-Host ''
Write-Host 'Provisioning complete. Qwen was intentionally skipped.'
Write-Host "STT: $sttDir"
Write-Host "TTS: $ttsDir / $piperDir"
Write-Host "LLM: $(Join-Path $llamaDir 'models/LFM3-1.7B-Q4_K_M.gguf')"
Write-Host "Runtime: $llamaDir"
