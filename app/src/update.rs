//! 版本更新：检查 GitHub Releases 上有没有新版本，用户确认后下载安装包、核对 SHA-256，
//! 再静默运行安装包完成升级。
//!
//! 只在窗口程序里跑：启动后过一会儿查一次，之后每天查一次；“关于”页可以手动查。
//!
//! 升级流程：下载后核对发布时附带的 `.sha256`，锁住文件再核对一次，然后以 `/SILENT /LaunchApp=1`
//! 运行安装包，状态变成 [`UpdateStatus::Launched`]，界面随即退出。界面已经是管理员权限时（平时都是）
//! 下载到只有管理员能写的目录，启动时不弹 UAC；没提权时下载到 `%TEMP%\ggyc-update`，启动时弹 UAC。
//! 安装包会停掉系统服务和残留进程、覆盖安装，装完按 `/LaunchApp=1` 把程序重新打开（见 installer/ggyc.iss）。
//!
//! 清理：安装日志写进程序自己的日志目录，跟着日志的保留规则（`diag`）过期删除；下载目录在每次
//! 自动检查（启动 10 秒后和之后每天）时删掉，更新完重新打开程序后安装包不会一直留着。

use std::{
    fs::File,
    io::Read as _,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context as _, bail};
use parking_lot::Mutex;
use serde::Deserialize;
use tokio::sync::{Notify, mpsc};

/// 最近 20 个 Release。不用 `/releases/latest`：仓库里还有存放 GStreamer 构建包的 Release，
/// 它可能被标成“最新”，这里只认 `vX.Y.Z` 标签的正式版。
const RELEASES_API: &str = "https://api.github.com/repos/MarushiruDonato/GGYC/releases?per_page=20";
/// 接口不可用时的备用来源。匿名调用接口每个 IP 每小时只有 60 次，共用出口 IP 的网络（运营商 NAT、
/// 公司网络）很容易用完而返回 403；Atom 订阅不占这个额度，但只有标签，没有草稿/预发布标记和附件信息
const RELEASES_ATOM: &str = "https://github.com/MarushiruDonato/GGYC/releases.atom";
const REPO_URL: &str = "https://github.com/MarushiruDonato/GGYC";

const FIRST_DELAY: Duration = Duration::from_secs(10);
const INTERVAL: Duration = Duration::from_secs(24 * 3600);
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(3600);
const API_TIMEOUT: Duration = Duration::from_secs(15);
/// 下载安装包的总时限；中途 30 秒收不到数据也算失败（见 `build_client`）
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// 下载进度最多这么频繁地通知界面重绘
const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);

/// 版本号的主、次、修订三段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u64, pub u64, pub u64);

impl Version {
    /// 解析 `1.2.3` 或 `v1.2.3`；带预发布后缀（如 `1.2.3-beta`）或段数不对的返回 None。
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.strip_prefix('v').unwrap_or(s);
        let mut parts = s.split('.');
        let mut next = || parts.next()?.parse::<u64>().ok();
        let v = Version(next()?, next()?, next()?);
        parts.next().is_none().then_some(v)
    }

    pub fn current() -> Self {
        Self::parse(env!("CARGO_PKG_VERSION")).expect("Cargo 版本号应为 X.Y.Z")
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    /// Release 页面地址（更新说明、手动下载）
    pub url: String,
    /// 安装包 `GGYC-Setup-X.Y.Z.exe` 和它的 `.sha256`；发布里缺任何一个都不能自动更新
    pub installer: Option<Installer>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installer {
    pub name: String,
    pub url: String,
    pub size: u64,
    pub sha256_url: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum UpdateStatus {
    #[default]
    NotChecked,
    Checking,
    UpToDate,
    Available(Release),
    /// 手动检查失败（自动检查失败只记日志，不打扰）
    Failed(String),
    /// 正在下载安装包，`total` 是字节数（服务器没给就用发布信息里的大小）
    Downloading { release: Release, done: u64, total: u64 },
    /// 下载核对完了，正在启动安装包（没提权时等用户点 UAC）
    Starting(Release),
    /// 安装包已经启动：界面应当马上退出，好让安装包覆盖文件
    Launched(Release),
    /// 下载、核对或启动安装包失败，可以重试或去网页手动下载
    InstallFailed { release: Release, reason: String },
}

impl UpdateStatus {
    /// 正在下载或安装，这期间不做定时检查，界面上也不能再点更新
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Downloading { .. } | Self::Starting(_) | Self::Launched(_))
    }

    /// 可以开始自动更新的那个版本
    pub fn installable(&self) -> Option<&Release> {
        match self {
            Self::Available(r) | Self::InstallFailed { release: r, .. } => Some(r),
            _ => None,
        }
    }
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

impl GhRelease {
    fn into_release(self) -> Option<Release> {
        let version = Version::parse(&self.tag_name)?;
        let name = format!("GGYC-Setup-{version}.exe");
        let sha_name = format!("{name}.sha256");
        let exe = self.assets.iter().find(|a| a.name == name);
        let sha = self.assets.iter().find(|a| a.name == sha_name);
        let installer = exe.zip(sha).map(|(exe, sha)| Installer {
            name: name.clone(),
            url: exe.browser_download_url.clone(),
            size: exe.size,
            sha256_url: sha.browser_download_url.clone(),
        });
        Some(Release { version, url: self.html_url, installer })
    }
}

/// 从 Releases 接口的返回里挑出版本号最大的正式版。
fn pick_latest(body: &[u8]) -> anyhow::Result<Option<Release>> {
    let list: Vec<GhRelease> = serde_json::from_slice(body)?;
    Ok(list
        .into_iter()
        .filter(|r| !r.draft && !r.prerelease)
        .filter_map(GhRelease::into_release)
        .max_by_key(|r| r.version))
}

/// 这次检查的结果怎么改界面状态。`manual` 是用户点了“检查更新”。
fn next_status(prev: &UpdateStatus, result: &anyhow::Result<Option<Release>>, current: Version, manual: bool) -> UpdateStatus {
    match result {
        Ok(Some(r)) if r.version > current => UpdateStatus::Available(r.clone()),
        Ok(_) => UpdateStatus::UpToDate,
        Err(e) if manual => UpdateStatus::Failed(format!("{e:#}")),
        // 自动检查失败：之前查到过的结果保留，没查到过就当没查
        Err(_) => match prev {
            UpdateStatus::Checking | UpdateStatus::Failed(_) => UpdateStatus::NotChecked,
            other => other.clone(),
        },
    }
}

/// `.sha256` 文件的内容是 `哈希值  文件名`，取出小写的哈希值。
fn parse_sha256_file(text: &str) -> anyhow::Result<String> {
    let hex = text.split_whitespace().next().unwrap_or_default().to_ascii_lowercase();
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("校验文件格式不对");
    }
    Ok(hex)
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 从 Atom 订阅里挑出版本号最大的 `vX.Y.Z` 标签。订阅不含附件信息，安装包和校验文件按
/// 发布流水线的固定命名拼出下载地址（不存在时下载会失败，界面上提示去网页下载）。
fn pick_latest_from_atom(feed: &str) -> Option<Release> {
    const MARK: &str = "/releases/tag/";
    feed.match_indices(MARK)
        .filter_map(|(i, _)| {
            let rest = &feed[i + MARK.len()..];
            let tag = &rest[..rest.find(|c: char| c == '"' || c == '<' || c.is_whitespace())?];
            let version = Version::parse(tag)?;
            let name = format!("GGYC-Setup-{version}.exe");
            let base = format!("{REPO_URL}/releases/download/{tag}");
            Some(Release {
                version,
                url: format!("{REPO_URL}/releases/tag/{tag}"),
                installer: Some(Installer {
                    url: format!("{base}/{name}"),
                    sha256_url: format!("{base}/{name}.sha256"),
                    name,
                    size: 0,
                }),
            })
        })
        .max_by_key(|r| r.version)
}

/// 先用接口查；接口失败（多半是匿名额度用完）再读 Atom 订阅。
async fn fetch_latest(client: &reqwest::Client) -> anyhow::Result<Option<Release>> {
    let api_err = match fetch_latest_api(client).await {
        Ok(r) => return Ok(r),
        Err(e) => e,
    };
    diag::log!("update: api failed ({api_err:#}), trying atom feed");
    let feed = async {
        let resp = client.get(RELEASES_ATOM).timeout(API_TIMEOUT).send().await?.error_for_status()?;
        anyhow::Ok(resp.text().await?)
    }
    .await
    .with_context(|| format!("{api_err:#}；备用来源也失败"))?;
    Ok(pick_latest_from_atom(&feed))
}

async fn fetch_latest_api(client: &reqwest::Client) -> anyhow::Result<Option<Release>> {
    let resp = client
        .get(RELEASES_API)
        .timeout(API_TIMEOUT)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        bail!("GitHub 返回 {status}");
    }
    pick_latest(&resp.bytes().await?)
}

fn build_client() -> anyhow::Result<reqwest::Client> {
    // reqwest 随 iroh 只开了 rustls-no-provider，要先指定加密实现；已经指定过时返回 Err，忽略即可
    let _ = rustls::crypto::ring::default_provider().install_default();
    Ok(reqwest::Client::builder()
        .user_agent(concat!("GGYC/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(API_TIMEOUT)
        .read_timeout(Duration::from_secs(30))
        .build()?)
}

enum Command {
    Check,
    Install(Release),
}

/// 后台更新线程的句柄。状态变了会 `notify_one` 构造时传入的 `wake`，界面据此刷新。
pub struct UpdateChecker {
    status: Arc<Mutex<UpdateStatus>>,
    commands: Option<mpsc::UnboundedSender<Command>>,
}

impl UpdateChecker {
    pub fn start(wake: Arc<Notify>) -> Self {
        let status = Arc::new(Mutex::new(UpdateStatus::NotChecked));
        // 当前 Release 与 Atom 回退都只提供 Inno Setup，不能让 Mac 下载、执行 .exe。
        if !cfg!(target_os = "windows") {
            return Self { status, commands: None };
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let status2 = status.clone();
        let spawned = std::thread::Builder::new().name("ggyc-update".into()).spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => return diag::warn!("update: runtime failed: {e}"),
            };
            rt.block_on(run(status2, rx, wake));
        });
        if let Err(e) = spawned {
            diag::warn!("update: thread failed: {e}");
        }
        Self { status, commands: Some(tx) }
    }

    pub fn status(&self) -> UpdateStatus {
        self.status.lock().clone()
    }

    /// 马上查一次（用户点了“检查更新”）。
    pub fn check_now(&self) {
        let mut s = self.status.lock();
        if s.is_busy() {
            return;
        }
        match &self.commands {
            Some(tx) if tx.send(Command::Check).is_ok() => *s = UpdateStatus::Checking,
            _ => *s = UpdateStatus::Failed("更新检查已关闭".into()),
        }
    }

    /// 用户确认后开始自动更新：下载、核对、运行安装包。
    pub fn install(&self, release: Release) {
        let mut s = self.status.lock();
        if s.is_busy() {
            return;
        }
        let total = release.installer.as_ref().map_or(0, |i| i.size);
        let sent = self.commands.as_ref().is_some_and(|tx| tx.send(Command::Install(release.clone())).is_ok());
        *s = if sent {
            UpdateStatus::Downloading { release, done: 0, total }
        } else {
            UpdateStatus::InstallFailed { release, reason: "更新功能已关闭".into() }
        };
    }
}

async fn run(status: Arc<Mutex<UpdateStatus>>, mut commands: mpsc::UnboundedReceiver<Command>, wake: Arc<Notify>) {
    let client = match build_client() {
        Ok(c) => c,
        Err(e) => return diag::warn!("update: client failed: {e:#}"),
    };
    let current = Version::current();
    let mut wait = FIRST_DELAY;
    // 安装包启动后一直锁着，直到界面退出
    let mut _installer_lock = None;
    loop {
        // 定时到了是自动检查；收到的命令都是用户点的
        let (command, manual) = tokio::select! {
            _ = tokio::time::sleep(wait) => (Command::Check, false),
            cmd = commands.recv() => match cmd {
                Some(cmd) => (cmd, true),
                None => return, // 界面没了
            },
        };
        match command {
            Command::Check => {
                if status.lock().is_busy() {
                    wait = INTERVAL;
                    continue;
                }
                if !manual {
                    clean_downloads();
                }
                let result = fetch_latest(&client).await;
                match &result {
                    Ok(Some(r)) => diag::log!("update: latest {} (current {current})", r.version),
                    Ok(None) => diag::log!("update: no release found"),
                    Err(e) => diag::warn!("update: check failed: {e:#}"),
                }
                wait = if result.is_err() { RETRY_AFTER_FAILURE } else { INTERVAL };
                let mut s = status.lock();
                // 检查期间用户点了更新：不覆盖
                if !s.is_busy() {
                    *s = next_status(&s, &result, current, manual);
                }
            }
            Command::Install(release) => {
                let next = match install(&client, &release, &status, &wake).await {
                    Ok(lock) => {
                        _installer_lock = Some(lock);
                        diag::log!("update: installer for {} launched", release.version);
                        UpdateStatus::Launched(release)
                    }
                    Err(e) => {
                        diag::warn!("update: install {} failed: {e:#}", release.version);
                        UpdateStatus::InstallFailed { release, reason: format!("{e:#}") }
                    }
                };
                *status.lock() = next;
            }
        }
        wake.notify_one();
    }
}

/// 下载安装包、核对哈希、启动安装包。成功返回时安装包已经在运行，返回的是锁着它的文件。
async fn install(
    client: &reqwest::Client,
    release: &Release,
    status: &Mutex<UpdateStatus>,
    wake: &Notify,
) -> anyhow::Result<File> {
    let Some(inst) = &release.installer else {
        bail!("这个版本没有附带安装包，请到网页上手动下载");
    };
    // 清掉以前留下的安装包；删不掉（比如上一个安装包还在运行）不影响这次
    clean_downloads();
    let dir = create_download_dir()?;

    let expected = async {
        let resp = client.get(&inst.sha256_url).timeout(API_TIMEOUT).send().await?.error_for_status()?;
        parse_sha256_file(&resp.text().await?)
    }
    .await
    .context("下载校验文件失败")?;

    let part = dir.join(format!("{}.part", inst.name));
    let actual = download(client, inst, &part, release, status, wake).await.context("下载安装包失败")?;
    if actual != expected {
        let _ = std::fs::remove_file(&part);
        bail!("安装包校验不通过，可能下载出错或被篡改");
    }
    let exe = dir.join(&inst.name);
    std::fs::rename(&part, &exe).context("保存安装包失败")?;

    *status.lock() = UpdateStatus::Starting(release.clone());
    wake.notify_one();
    let log = install_log_path(&dir, release.version);
    // /SILENT：不显示安装向导，只显示进度条；出错时的提示框照常弹出
    // /LaunchApp=1：装完以当前用户身份打开程序窗口（installer/ggyc.iss 的 CurStepChanged）
    let params = format!("/SILENT /SP- /NORESTART /LaunchApp=1 /LOG=\"{}\"", log.display());
    tokio::task::spawn_blocking(move || launch_verified(&exe, &expected, |path| launch_installer(path, &params)))
        .await
        .context("启动安装程序失败")?
}

/// 锁住安装包（别人不能写、删、改名），按锁住的内容重新核对哈希，通过了才交给 `launch`。
/// 返回的文件要一直拿着，丢掉就解锁。
fn launch_verified(exe: &Path, expected: &str, launch: impl FnOnce(&Path) -> anyhow::Result<()>) -> anyhow::Result<File> {
    let mut options = File::options();
    options.read(true);
    #[cfg(target_os = "windows")]
    std::os::windows::fs::OpenOptionsExt::share_mode(
        &mut options,
        windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ,
    );
    let mut file = options.open(exe).context("无法锁定安装包")?;
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match file.read(&mut buf).context("读取安装包失败")? {
            0 => break,
            n => hash.update(&buf[..n]),
        }
    }
    if to_hex(hash.finish().as_ref()) != expected {
        bail!("安装包在下载后被改动过，已取消启动");
    }
    // 启动锁住的这个文件本身：下载目录的某一级是链接时，链接可能在核对后被改指别处
    #[cfg(target_os = "windows")]
    let path = crate::platform::final_path(&file)?;
    #[cfg(not(target_os = "windows"))]
    let path = exe.to_path_buf();
    launch(&path)?;
    Ok(file)
}

/// 提权时下载目录的名字前缀，后面是随机数。
#[cfg(target_os = "windows")]
const ADMIN_DIR_PREFIX: &str = "ggyc-update-";

/// 没提权时安装包下载到这里。
fn user_download_dir() -> PathBuf {
    std::env::temp_dir().join("ggyc-update")
}

/// 建下载目录。已经提权时放到只有管理员能写的新目录里（这时启动安装包不弹 UAC，不能让普通权限的程序碰它）；
/// 没提权建不出这样的目录，用用户的临时目录，靠启动前锁住文件并重新核对。
fn create_download_dir() -> anyhow::Result<PathBuf> {
    #[cfg(target_os = "windows")]
    if media_win::input::is_elevated() {
        return crate::platform::create_admin_dir(ADMIN_DIR_PREFIX);
    }
    let dir = user_download_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("创建 {} 失败", dir.display()))?;
    Ok(dir)
}

/// 删掉上次更新留下的安装包。更新完程序是安装包重新打开的，到第一次自动检查（10 秒后）时安装包早已退出；
/// 万一还占着删不掉，下次再删。
fn clean_downloads() {
    #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
    let mut dirs = vec![user_download_dir()];
    #[cfg(target_os = "windows")]
    if media_win::input::is_elevated()
        && let Ok(temp) = crate::platform::system_temp_dir()
        && let Ok(entries) = std::fs::read_dir(temp)
    {
        dirs.extend(
            entries
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with(ADMIN_DIR_PREFIX))
                .map(|e| e.path()),
        );
    }
    for dir in dirs.iter().filter(|d| d.exists()) {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => diag::log!("update: removed {}", dir.display()),
            Err(e) => diag::log!("update: cannot remove {} yet: {e}", dir.display()),
        }
    }
}

/// 安装日志放进程序的日志目录（`install-X.Y.Z.log`），由日志的保留规则过期删除；
/// 没有日志目录时放在下载目录里。
fn install_log_path(download_dir: &Path, version: Version) -> PathBuf {
    let name = format!("install-{version}.log");
    diag::current_path()
        .and_then(|p| p.parent().map(|d| d.join(&name)))
        .unwrap_or_else(|| download_dir.join(name))
}

/// 边下载边算 SHA-256，返回小写十六进制哈希。
async fn download(
    client: &reqwest::Client,
    inst: &Installer,
    path: &Path,
    release: &Release,
    status: &Mutex<UpdateStatus>,
    wake: &Notify,
) -> anyhow::Result<String> {
    use std::io::Write as _;
    let mut resp = client.get(&inst.url).timeout(DOWNLOAD_TIMEOUT).send().await?.error_for_status()?;
    let total = resp.content_length().filter(|&n| n > 0).unwrap_or(inst.size);
    let mut file = std::io::BufWriter::new(std::fs::File::create(path)?);
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut done = 0u64;
    let mut last_notify = Instant::now();
    while let Some(chunk) = resp.chunk().await? {
        file.write_all(&chunk)?;
        hash.update(&chunk);
        done += chunk.len() as u64;
        if last_notify.elapsed() >= PROGRESS_INTERVAL {
            last_notify = Instant::now();
            *status.lock() = UpdateStatus::Downloading { release: release.clone(), done, total };
            wake.notify_one();
        }
    }
    file.into_inner().map_err(|e| e.into_error())?.sync_all()?;
    if total > 0 && done != total {
        bail!("下载不完整（{done}/{total} 字节）");
    }
    Ok(to_hex(hash.finish().as_ref()))
}

#[cfg(target_os = "windows")]
fn launch_installer(exe: &Path, params: &str) -> anyhow::Result<()> {
    crate::platform::run_installer(exe, params)
}

#[cfg(not(target_os = "windows"))]
fn launch_installer(_exe: &Path, _params: &str) -> anyhow::Result<()> {
    bail!("这个系统暂不支持自动更新")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(v: Version) -> Release {
        Release { version: v, url: "u".into(), installer: None }
    }

    #[test]
    fn parses_versions() {
        assert_eq!(Version::parse("v0.1.0"), Some(Version(0, 1, 0)));
        assert_eq!(Version::parse("1.12.3"), Some(Version(1, 12, 3)));
        assert_eq!(Version::parse("1.2"), None);
        assert_eq!(Version::parse("1.2.3.4"), None);
        assert_eq!(Version::parse("1.2.3-beta"), None);
        assert_eq!(Version::parse("gstreamer-1.28.7"), None);
        assert!(Version(0, 10, 0) > Version(0, 9, 9));
        assert_eq!(Version::current().to_string(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn picks_highest_stable_release() {
        let body = br#"[
            {"tag_name":"gstreamer-1.28.7","html_url":"g","draft":false,"prerelease":false},
            {"tag_name":"v0.3.0","html_url":"draft","draft":true,"prerelease":false},
            {"tag_name":"v0.2.1-rc1","html_url":"rc","draft":false,"prerelease":false},
            {"tag_name":"v0.2.5","html_url":"pre","draft":false,"prerelease":true},
            {"tag_name":"v0.1.0","html_url":"a","draft":false,"prerelease":false},
            {"tag_name":"v0.2.0","html_url":"b","draft":false,"prerelease":false,"assets":[
                {"name":"GGYC-Setup-0.2.0.exe","browser_download_url":"https://x/exe","size":123},
                {"name":"GGYC-Setup-0.2.0.exe.sha256","browser_download_url":"https://x/sha","size":90}
            ]}
        ]"#;
        let r = pick_latest(body).unwrap().unwrap();
        assert_eq!(r.version, Version(0, 2, 0));
        assert_eq!(r.url, "b");
        assert_eq!(
            r.installer,
            Some(Installer {
                name: "GGYC-Setup-0.2.0.exe".into(),
                url: "https://x/exe".into(),
                size: 123,
                sha256_url: "https://x/sha".into(),
            })
        );
        assert_eq!(pick_latest(b"[]").unwrap(), None);
        assert!(pick_latest(b"{\"message\":\"rate limited\"}").is_err());
    }

    #[test]
    fn installer_needs_both_assets() {
        let body = br#"[{"tag_name":"v0.2.0","html_url":"b","assets":[
            {"name":"GGYC-Setup-0.2.0.exe","browser_download_url":"https://x/exe","size":1},
            {"name":"GGYC-Setup-0.1.0.exe.sha256","browser_download_url":"https://x/old","size":1}
        ]}]"#;
        assert_eq!(pick_latest(body).unwrap().unwrap().installer, None);
    }

    #[test]
    fn picks_latest_from_atom_feed() {
        let feed = r#"<feed><entry><link rel="alternate" type="text/html" href="https://github.com/MarushiruDonato/GGYC/releases/tag/v0.2.0"/></entry>
            <entry><link href="https://github.com/MarushiruDonato/GGYC/releases/tag/gstreamer-1.28.7"/></entry>
            <entry><link href="https://github.com/MarushiruDonato/GGYC/releases/tag/v0.10.1"/></entry>
            <entry><link href="https://github.com/MarushiruDonato/GGYC/releases/tag/v0.11.0-rc1"/></entry></feed>"#;
        let r = pick_latest_from_atom(feed).unwrap();
        assert_eq!(r.version, Version(0, 10, 1));
        assert_eq!(r.url, "https://github.com/MarushiruDonato/GGYC/releases/tag/v0.10.1");
        let inst = r.installer.unwrap();
        assert_eq!(inst.url, "https://github.com/MarushiruDonato/GGYC/releases/download/v0.10.1/GGYC-Setup-0.10.1.exe");
        assert_eq!(inst.sha256_url, format!("{}.sha256", inst.url));
        assert_eq!(pick_latest_from_atom("<feed></feed>"), None);
    }

    #[test]
    fn parses_checksum_file() {
        let hex = "85882b5b867c0e34b70550db7ea14d2c5593f83579dda937e8770cd543d9c2d8";
        assert_eq!(parse_sha256_file(&format!("{}  GGYC-Setup-0.1.0.exe\r\n", hex.to_uppercase())).unwrap(), hex);
        assert!(parse_sha256_file("").is_err());
        assert!(parse_sha256_file("abc  x.exe").is_err());
        let digest = ring::digest::digest(&ring::digest::SHA256, b"abc");
        assert_eq!(to_hex(digest.as_ref()), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    /// 目录名带进程号和序号，测试之间互不影响
    fn scratch_installer(name: &str, content: &[u8]) -> (PathBuf, PathBuf, String) {
        let dir = std::env::temp_dir().join(format!("ggyc-update-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("setup.exe");
        std::fs::write(&exe, content).unwrap();
        let hash = to_hex(ring::digest::digest(&ring::digest::SHA256, content).as_ref());
        (dir, exe, hash)
    }

    #[test]
    fn a_replaced_installer_is_not_launched() {
        let (dir, exe, hash) = scratch_installer("replaced", b"downloaded");
        std::fs::write(&exe, b"something else").unwrap();
        let mut launched = false;
        let result = launch_verified(&exe, &hash, |_| {
            launched = true;
            Ok(())
        });
        assert!(result.is_err() && !launched);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn the_installer_cannot_be_swapped_while_the_guard_is_held() {
        let (dir, exe, hash) = scratch_installer("locked", b"downloaded");
        let tamper = |exe: &Path| {
            assert!(std::fs::write(exe, b"evil").is_err(), "overwrite");
            assert!(std::fs::remove_file(exe).is_err(), "delete");
            assert!(std::fs::rename(exe, exe.with_extension("old")).is_err(), "rename");
            assert!(std::fs::rename(&dir, dir.with_extension("old")).is_err(), "rename directory");
        };
        let guard = launch_verified(&exe, &hash, |path| {
            // 启动安装包时要能读到它
            assert_eq!(std::fs::read(path).unwrap(), b"downloaded");
            tamper(path);
            Ok(())
        })
        .unwrap();
        tamper(&exe);
        drop(guard);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn status_transitions() {
        let cur = Version(0, 1, 0);
        let newer = release(Version(0, 2, 0));
        let avail = UpdateStatus::Available(newer.clone());
        let err = || -> anyhow::Result<Option<Release>> { Err(anyhow::anyhow!("offline")) };

        assert_eq!(next_status(&UpdateStatus::NotChecked, &Ok(Some(newer.clone())), cur, false), avail);
        assert_eq!(next_status(&avail, &Ok(Some(release(cur))), cur, false), UpdateStatus::UpToDate);
        assert_eq!(next_status(&UpdateStatus::Checking, &Ok(None), cur, true), UpdateStatus::UpToDate);
        // 自动检查失败不覆盖已有结果，也不显示失败
        assert_eq!(next_status(&avail, &err(), cur, false), avail);
        assert_eq!(next_status(&UpdateStatus::Checking, &err(), cur, false), UpdateStatus::NotChecked);
        assert_eq!(next_status(&UpdateStatus::Checking, &err(), cur, true), UpdateStatus::Failed("offline".into()));

        let failed = UpdateStatus::InstallFailed { release: newer.clone(), reason: "x".into() };
        assert_eq!(failed.installable(), Some(&newer));
        assert!(UpdateStatus::Starting(newer.clone()).is_busy());
        assert!(!failed.is_busy());
    }
}
