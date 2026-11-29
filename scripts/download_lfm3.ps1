# First-run downloader for the default local model.
# Source: LiquidAI/LFM3-1.7B-GGUF (official) - LFM Open License v1.0.
#   commercial use allowed below $10M annual revenue; ship LICENSE with the app.

$ErrorActionPreference = 'Stop'
$Url      = 'https://huggingface.co/LiquidAI/LFM3-1.7B-GGUF/resolve/main/LFM3-1.7B-Q4_K_M.gguf?download=true'
$License  = 'https://huggingface.co/LiquidAI/LFM3-1.7B-GGUF/resolve/main/LICENSE?download=true'
$Expected = 1099627808
$Sha256   = '3793e1e6e2266919d6e015287221b41100175a98eddaba92e111aed3b05c93c4'
$Root     = Split-Path -Parent $PSScriptRoot
$Dir      = Join-Path $Root 'assets\llama-cpp\models'
$Target   = Join-Path $Dir 'LFM3-1.7B-Q4_K_M.gguf'
$Part     = "$Target.part"
$LicenseFile = Join-Path $Dir 'LFM3-LICENSE.txt'

New-Item -ItemType Directory -Force -Path $Dir | Out-Null

if (Test-Path $Target) {
    $item = Get-Item $Target
    if ($item.Length -eq $Expected -and (Get-FileHash $Target -Algorithm SHA256).Hash.ToLowerInvariant() -eq $Sha256) {
        Write-Output "model: already present ($Expected bytes, sha256 verified)"
    } else {
        Write-Warning 'model: existing file is incomplete or corrupt; removing it'
        Remove-Item $Target -Force
    }
}

if (-not (Test-Path $Target)) {
    Write-Output "model: downloading LFM3-1.7B-Q4_K_M.gguf (~1.0 GB) from Hugging Face..."
    Write-Output "       $Url"
    $curl = Get-Command curl.exe -ErrorAction SilentlyContinue
    if ($curl) {
        & curl.exe -L --fail --retry 3 --retry-delay 2 --progress-bar -o $Part $Url
    } else {
        Invoke-WebRequest -Uri $Url -OutFile $Part -UseBasicParsing -TimeoutSec 3600
    }
    if ((Get-Item $Part).Length -ne $Expected) {
        Remove-Item $Part -Force -ErrorAction SilentlyContinue
        throw "download size mismatch: expected $Expected bytes"
    }
    $hash = (Get-FileHash $Part -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($hash -ne $Sha256) {
        Remove-Item $Part -Force -ErrorAction SilentlyContinue
        throw "sha256 mismatch: got $hash"
    }
    Move-Item $Part $Target -Force
    Write-Output 'model: downloaded and verified'
}

if (-not (Test-Path $LicenseFile)) {
    try {
        if ($curl) { & curl.exe -L --fail --silent -o $LicenseFile $License }
        else { Invoke-WebRequest -Uri $License -OutFile $LicenseFile -UseBasicParsing }
        Write-Output 'license: saved assets\llama-cpp\models\LFM3-LICENSE.txt'
    } catch {
        Write-Warning "license: could not download ($_); copy it manually before shipping"
    }
}

Write-Output "model: ready at $Target"
