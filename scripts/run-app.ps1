param(
    [Parameter(Mandatory = $true, Position = 0)]
    [ValidateSet("bench", "gui", "host")]
    [string]$Command,
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$ArgsRest
)

$ErrorActionPreference = "Stop"
# 优先用仓库里的 third_party\gstreamer（scripts\fetch-gstreamer.ps1 拉下来的），没有时用环境变量指的那份
$GstRoot = Join-Path (Split-Path -Parent $PSScriptRoot) "third_party\gstreamer"
if (-not (Test-Path (Join-Path $GstRoot "bin")) -and $env:GSTREAMER_1_0_ROOT_MSVC_X86_64) {
    $GstRoot = $env:GSTREAMER_1_0_ROOT_MSVC_X86_64
}
$GstBin = Join-Path $GstRoot "bin"
if (-not (Test-Path $GstBin)) { throw "找不到 GStreamer，先执行 scripts\fetch-gstreamer.ps1" }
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
