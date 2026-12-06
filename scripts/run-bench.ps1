param(
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$ArgsRest
)

$ErrorActionPreference = "Stop"
$GstBin = "D:\gstreamer\1.0\msvc_x86_64\bin"
if (Test-Path $GstBin) {
    $env:PATH = "$GstBin;$env:PATH"
}

$RepoRoot = Split-Path -Parent $PSScriptRoot
Push-Location $RepoRoot
try {
    cargo run --release -p app -- bench @ArgsRest
} finally {
    Pop-Location
}
