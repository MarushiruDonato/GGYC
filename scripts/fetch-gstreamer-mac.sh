#!/usr/bin/env bash
# 解包官方 SDK，不写 /Library，也不执行安装包脚本。
set -euo pipefail
cd "$(dirname "$0")/.."
version=1.28.7
work="$PWD/target/mac-work"
sdk="$PWD/target/mac-gstreamer"
mkdir -p "$work"
if [[ -f "$sdk/.version" && "$(cat "$sdk/.version")" == "$version" ]]; then
    exit 0
fi
tmp="$(mktemp -d "$work/sdk.XXXXXXXX")"
trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp/root"

extract() {
    local name="gstreamer-1.0-$1$version-universal.pkg" sha="$2"
    local file="$work/$name"
    if [[ ! -f "$file" ]]; then
        curl -fL --retry 3 -o "$tmp/$name" "https://gstreamer.freedesktop.org/data/pkg/osx/$version/$name"
        mv "$tmp/$name" "$file"
    fi
    if ! echo "$sha  $file" | shasum -a 256 -c -; then
        echo "校验失败，请删除 $file 后重试" >&2
        exit 1
    fi
    pkgutil --expand-full "$file" "$tmp/pkg"
    for payload in "$tmp/pkg"/*.pkg/Payload; do
        for dir in lib libexec bin include share; do
            if [[ -d "$payload/$dir" ]]; then
                mkdir -p "$tmp/root/$dir"
                # Rust 绑定使用动态库，无需保存 SDK 的静态归档。
                /usr/bin/rsync -a --exclude='*.a' "$payload/$dir/" "$tmp/root/$dir/"
            fi
        done
    done
    rm -rf "$tmp/pkg"
}
extract '' 529fdf4a4027d942e59b5b3564f6400adaa008f63ce5f3fed4ffe35d73911994
extract devel- 72a44870cf02472cbf6e9a84bcc25ee6807dd1c26659a112066373544d365e7a
test -f "$tmp/root/lib/pkgconfig/gstreamer-app-1.0.pc"
echo "$version" > "$tmp/root/.version"
if [[ -e "$sdk" ]]; then mv "$sdk" "$tmp/old"; fi
mv "$tmp/root" "$sdk"
