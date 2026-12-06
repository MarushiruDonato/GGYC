param(
    [string]$GstRoot = $(if ($env:GSTREAMER_1_0_ROOT_MSVC_X86_64) { $env:GSTREAMER_1_0_ROOT_MSVC_X86_64.TrimEnd('\', '/') } else { "D:\gstreamer\1.0\msvc_x86_64" }),
    [string]$Config = "Release"
)

$ErrorActionPreference = "Stop"
$NativeDir = $PSScriptRoot
$BuildDir = Join-Path $NativeDir "build\cmake"

cmake -S $NativeDir -B $BuildDir -G "Visual Studio 17 2022" -A x64 "-DGST_ROOT=$GstRoot"
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

cmake --build $BuildDir --config $Config --parallel
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "Built plugins in $(Join-Path $NativeDir 'build\plugins')"
