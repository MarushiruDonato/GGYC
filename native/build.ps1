param(
    # 默认用仓库里的 third_party\gstreamer（scripts\fetch-gstreamer.ps1 拉下来的）；没有时用环境变量指的那份
    [string]$GstRoot,
    [string]$Config = "Release"
)

$ErrorActionPreference = "Stop"
if (-not $GstRoot) {
    $GstRoot = Join-Path (Split-Path -Parent $PSScriptRoot) "third_party\gstreamer"
    if (-not (Test-Path (Join-Path $GstRoot "bin")) -and $env:GSTREAMER_1_0_ROOT_MSVC_X86_64) {
        $GstRoot = $env:GSTREAMER_1_0_ROOT_MSVC_X86_64
    }
}
$GstRoot = $GstRoot.TrimEnd('\', '/') -replace '\\', '/'
$NativeDir = $PSScriptRoot
$BuildDir = Join-Path $NativeDir "build\cmake"

cmake -S $NativeDir -B $BuildDir -G "Visual Studio 17 2022" -A x64 "-DGST_ROOT=$GstRoot"
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

cmake --build $BuildDir --config $Config --parallel
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "Built plugins in $(Join-Path $NativeDir 'build\plugins')"
