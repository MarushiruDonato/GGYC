param(
    [Parameter(Mandatory = $true, Position = 0)]
    [ValidateSet("bench", "gui", "host")]
    [string]$Command,
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$ArgsRest
)

$ErrorActionPreference = "Stop"
$GstRoot = $env:GSTREAMER_1_0_ROOT_MSVC_X86_64
if (-not $GstRoot) { $GstRoot = "D:\gstreamer\1.0\msvc_x86_64" }
$GstBin = Join-Path $GstRoot "bin"
$OriginalPath = $env:PATH
if (Test-Path $GstBin) {
    $env:PATH = "$GstBin;$env:PATH"
}

$RepoRoot = Split-Path -Parent $PSScriptRoot
Push-Location $RepoRoot
try {
    cargo run --release -p app -- $Command @ArgsRest
    $Code = $LASTEXITCODE
} finally {
    Pop-Location
    $env:PATH = $OriginalPath
}
exit $Code
