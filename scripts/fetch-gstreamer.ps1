# 把构建和运行要用的 GStreamer 1.28.7（MSVC 64 位）拉到仓库的 third_party\gstreamer。
# 构建前执行一次即可；已经拉过且版本对得上时什么都不做。
#
#   .\scripts\fetch-gstreamer.ps1                    从 GitHub Release 下载
#   .\scripts\fetch-gstreamer.ps1 -Zip <压缩包路径>   用本地的压缩包（scripts\pack-gstreamer.py 打出来的）
#   .\scripts\fetch-gstreamer.ps1 -Force             重新拉取
#
# 压缩包由 scripts\pack-gstreamer.py 从官方安装包里挑出需要的部分打成，换包后要同步改下面的 $Sha256。
param(
    [string]$Zip,
    [switch]$Force
)

$ErrorActionPreference = "Stop"
$Version = "1.28.7"
$Sha256 = "d54610d92fe68bf7fd05bac242863a866cb9575d0cea3a8d34d6d8cfbaa2e9b8"
$Repo = "MarushiruDonato/GGYC"
$Tag = "gstreamer-$Version"
$Asset = "gstreamer-$Version-msvc-x86_64.zip"

$RepoRoot = Split-Path -Parent $PSScriptRoot
$Dest = Join-Path $RepoRoot "third_party\gstreamer"
$Stamp = Join-Path $Dest ".fetched"

if (-not $Force -and (Test-Path $Stamp) -and ((Get-Content $Stamp -Raw).Trim() -eq $Sha256)) {
    Write-Host "GStreamer $Version 已经在 $Dest"
    exit 0
}

$Download = $null
if (-not $Zip) {
    $Download = Join-Path ([System.IO.Path]::GetTempPath()) "ggyc-$Asset"
    $Url = "https://github.com/$Repo/releases/download/$Tag/$Asset"
    Write-Host "下载 $Url"
    try {
        Invoke-WebRequest -Uri $Url -OutFile $Download -UseBasicParsing
    } catch {
        # 仓库没公开时匿名下载不到，改用已登录的 gh
        if (-not (Get-Command gh -ErrorAction SilentlyContinue)) {
            throw "下载失败：$($_.Exception.Message)。仓库未公开时需要先安装并登录 GitHub CLI（gh），或者用 -Zip 指定本地压缩包。"
        }
        Write-Host "直接下载失败，改用 gh release download"
        Remove-Item $Download -ErrorAction SilentlyContinue
        gh release download $Tag --repo $Repo --pattern $Asset --output $Download --clobber
        if ($LASTEXITCODE -ne 0) { throw "gh release download 失败（退出码 $LASTEXITCODE）" }
    }
    $Zip = $Download
}

try {
    $Actual = (Get-FileHash -Algorithm SHA256 $Zip).Hash.ToLower()
    if ($Actual -ne $Sha256) {
        throw "压缩包校验失败：应为 $Sha256，实际为 $Actual"
    }

    # 先解到旁边的临时目录，成功后再换上去，中途失败不会留下半个目录
    $Staging = "$Dest.new"
    if (Test-Path $Staging) { Remove-Item $Staging -Recurse -Force }
    New-Item -ItemType Directory -Force (Split-Path -Parent $Dest) | Out-Null
    Expand-Archive -Path $Zip -DestinationPath $Staging
    Set-Content -Path (Join-Path $Staging ".fetched") -Value $Sha256 -Encoding ascii
    if (Test-Path $Dest) { Remove-Item $Dest -Recurse -Force }
    Rename-Item $Staging (Split-Path -Leaf $Dest)
} finally {
    if ($Download) { Remove-Item $Download -ErrorAction SilentlyContinue }
}

Write-Host "GStreamer $Version 已解压到 $Dest"
