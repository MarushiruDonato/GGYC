# 生成 Windows 安装包：编译 → 收集文件 → Inno Setup 打包。
# 输出 target\installer\GGYC-Setup-<版本>.exe，版本号取自工作区 Cargo.toml。
#
# 需要：Visual Studio 生成工具、GStreamer 1.28.7 MSVC、native\build\plugins 下的两个自建插件
# （先跑 native\build.ps1）、Python、objdump（MSYS2）、Inno Setup 6（ISCC.exe）。
# 第三方许可声明 THIRD-PARTY-NOTICES.txt 要事先生成好并提交（依赖变了就重跑 scripts\gen-third-party-notices.py）。

$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $PSScriptRoot
Push-Location $Root
try {
    $version = (Select-String -Path Cargo.toml -Pattern '^version\s*=\s*"([^"]+)"').Matches[0].Groups[1].Value
    Write-Host "GG远程 $version"

    $iscc = @(
        (Get-Command ISCC.exe -ErrorAction SilentlyContinue).Source,
        "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
        "$env:ProgramFiles\Inno Setup 6\ISCC.exe",
        "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe"
    ) | Where-Object { $_ -and (Test-Path $_) } | Select-Object -First 1
    if (-not $iscc) { throw "找不到 Inno Setup 6 的 ISCC.exe" }

    cargo build --release -p app
    if ($LASTEXITCODE -ne 0) { throw "编译失败" }
    python scripts\bundle-win-client.py
    if ($LASTEXITCODE -ne 0) { throw "收集文件失败" }

    & $iscc /Qp "/DAppVersion=$version" "/DStageDir=$Root\target\ggyc-stage" installer\ggyc.iss
    if ($LASTEXITCODE -ne 0) { throw "Inno Setup 打包失败" }
    $out = Get-Item "target\installer\GGYC-Setup-$version.exe"
    Write-Host ("安装包：{0}（{1:N1} MB）" -f $out.FullName, ($out.Length / 1MB))
} finally {
    Pop-Location
}
