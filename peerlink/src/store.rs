//! 本机数据：设备身份密钥和已配对设备列表。

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use iroh::{EndpointId, SecretKey};
use serde::{Deserialize, Serialize};

use crate::Platform;

/// 一台已配对的设备。ID 都是对方的公钥，连接时由 TLS 握手验证。
///
/// 装了系统服务的 Windows 机器有两个身份：被控身份由服务保管（开机未登录也在），
/// 主控身份在用户自己的数据目录里。`id` 是对方的被控身份（我们去连它），
/// `controller_id` 是对方的主控身份（它来连我们时用的）。对方只有一个身份时（没装服务、
/// 旧版本配对的记录）`controller_id` 为空，两者都是 `id`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    pub name: String,
    pub id: EndpointId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller_id: Option<EndpointId>,
    /// 配对时告诉对方的本机被控身份（对方以后连这个）。旧记录没有，说明对方记着的是本机原来那个
    /// 唯一的身份：装了系统服务以后，界面还得用那个身份接着当被控端，直到重新配对（见 app 的 backend）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_host_id: Option<EndpointId>,
    /// 本机完成配对的时间，不来自对端。旧记录为 0，服务据此识别撤销后重放的旧快照。
    #[serde(default)]
    pub paired_at_ns: u64,
    /// 对方的系统。旧版本配对的记录没有，等对方在线或连过来时补上。
    #[serde(default, deserialize_with = "Platform::lenient", skip_serializing_if = "Option::is_none")]
    pub platform: Option<Platform>,
    /// 对方支持传文件。在线时由对方报告，不支持的旧版不会报告。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub files: bool,
}

/// 本机墙钟时间（纳秒）。配对时间和撤销时间都用它，同一台机器上的界面、命令行和服务可以互相比较。
pub fn timestamp_ns() -> u64 {
    local_timestamp()
}

fn local_timestamp() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default().as_nanos().min(u64::MAX as u128) as u64
}

type Revocations = BTreeMap<String, u64>;

/// Only an explicit local revocation can tell a former peer it was removed.
pub(crate) enum PeerAccess {
    Paired(Device),
    Revoked,
    Unknown,
}

impl Device {
    fn revoked(&self, removed: &Revocations) -> bool {
        !removed.is_empty() && std::iter::once(self.id).chain(self.controller_id).any(|id| {
            removed.get(&id.to_string()).is_some_and(|at| self.paired_at_ns <= *at)
        })
    }

    /// 对方只能控制别人、不能被连接。
    pub fn controller_only(&self) -> bool {
        self.platform.is_some_and(Platform::controller_only)
    }

    /// `remote` 是不是这台设备（被控身份和主控身份都算）。
    pub fn is(&self, remote: EndpointId) -> bool {
        self.id == remote || self.controller_id == Some(remote)
    }
}

/// 设备身份文件。搬数据目录时最后一个复制，它出现在新目录里就说明别的文件都搬完了。
#[cfg(windows)]
const SECRET_FILE: &str = "secret.key";

/// 把旧数据目录整体搬到新位置。新位置已经有设备身份时什么都不做（已经搬过，或者新装后生成过）。
/// 先尝试直接改名（同一个磁盘上瞬间完成）；不行就逐个复制，复制完把旧目录改名为 `ggyc.migrated` 留作备份。
///
/// 逐个复制时设备身份放到最后，每个文件都先复制成临时名再改名：中途失败的话新目录里没有身份文件，
/// 下次启动会接着搬（已经完整复制过的文件跳过）。之前身份文件可能先复制过去、配对记录没复制成，
/// 下次启动看到身份文件就当作搬完了，配对过的设备全没了。
///
/// 返回 false 表示旧目录里有数据、但这次没搬成：调用方这次应该继续用旧目录，
/// 否则新目录里会生成一个新身份，以后再也不会搬了。
#[cfg(windows)]
fn migrate_legacy_dir(legacy: &Path, dir: &Path) -> bool {
    if dir.join(SECRET_FILE).exists() || !legacy.join(SECRET_FILE).exists() {
        return true;
    }
    if !dir.exists() && fs::rename(legacy, dir).is_ok() {
        diag::log!("store: data dir moved from {} to {}", legacy.display(), dir.display());
        return true;
    }
    let copied = (|| -> Result<()> {
        copy_dir(legacy, dir, true)?;
        copy_file_atomic(&legacy.join(SECRET_FILE), &dir.join(SECRET_FILE))?;
        Ok(())
    })();
    match copied {
        Ok(()) => {
            // 留作备份；改名失败也算搬完了（新目录里什么都有了）
            match fs::rename(legacy, legacy.with_file_name("ggyc.migrated")) {
                Ok(()) => diag::log!(
                    "store: data copied from {} to {}, old dir renamed to ggyc.migrated",
                    legacy.display(),
                    dir.display()
                ),
                Err(err) => diag::warn!("store: data copied to {}, renaming the old dir failed: {err}", dir.display()),
            }
            true
        }
        Err(err) => {
            diag::warn!("store: migrating legacy data dir failed, using {} for now: {err:#}", legacy.display());
            false
        }
    }
}

/// 复制目录。`skip_secret` 时跳过顶层的设备身份文件（由调用方最后复制）。
/// 目标已经存在的文件不覆盖：那是上次中途失败前已经完整复制过的（每个文件都是复制完才改成正式名字）。
#[cfg(windows)]
fn copy_dir(from: &Path, to: &Path, skip_secret: bool) -> Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        if skip_secret && entry.file_name() == SECRET_FILE {
            continue;
        }
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target, false)?;
        } else if !target.exists() {
            copy_file_atomic(&entry.path(), &target)?;
        }
    }
    Ok(())
}

/// 先复制成临时名再改名：目标要么不存在，要么是完整的文件。
#[cfg(windows)]
fn copy_file_atomic(from: &Path, to: &Path) -> Result<()> {
    let mut tmp = to.as_os_str().to_owned();
    tmp.push(".migrating");
    let tmp = PathBuf::from(tmp);
    fs::copy(from, &tmp).with_context(|| format!("复制 {} 失败", from.display()))?;
    fs::rename(&tmp, to).with_context(|| format!("改名 {} 失败", tmp.display()))?;
    Ok(())
}

#[derive(Clone)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// 数据目录，可用环境变量 `GGYC_HOME` 覆盖（方便在同一台机器上模拟两台设备）。
    ///
    /// - Windows：`%LOCALAPPDATA%\GGYC`。设备身份只属于这台电脑，不能放在会随账号漫游到别的电脑的
    ///   `%APPDATA%`（Roaming）里，否则两台电脑会用同一个身份互相挤掉。0.1.0 及以前放在
    ///   `%APPDATA%\ggyc`，第一次运行新版本时整体搬过来。
    /// - 其他系统：系统配置目录下的 `ggyc`（macOS 是 `~/Library/Application Support/ggyc`）。
    pub fn open() -> Result<Self> {
        if let Some(p) = std::env::var_os("GGYC_HOME") {
            return Self::at(PathBuf::from(p));
        }
        #[cfg(windows)]
        {
            let dir = dirs::data_local_dir().context("找不到 %LOCALAPPDATA%")?.join("GGYC");
            if let Some(legacy) = dirs::config_dir().map(|d| d.join("ggyc"))
                && !migrate_legacy_dir(&legacy, &dir)
            {
                // 这次没搬成：先接着用旧目录，下次启动再搬
                return Self::at(legacy);
            }
            Self::at(dir)
        }
        #[cfg(not(windows))]
        {
            Self::at(dirs::config_dir().context("找不到系统配置目录")?.join("ggyc"))
        }
    }

    /// 使用指定的数据目录。
    pub fn at(dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&dir).with_context(|| format!("无法创建目录 {}", dir.display()))?;
        Ok(Self { dir })
    }

    /// 数据目录。界面程序可以把自己的设置也放在这里。
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 读取设备密钥，首次运行时生成。
    pub fn secret_key(&self) -> Result<SecretKey> {
        let path = self.dir.join("secret.key");
        if let Some(key) = read_key(&path)? {
            return Ok(key);
        }
        // 两个进程同时首次运行时，只能有一个生成密钥，另一个读它生成的。
        let _lock = self.lock()?;
        if let Some(key) = read_key(&path)? {
            return Ok(key);
        }
        let key = SecretKey::generate();
        write_atomic(&path, to_hex(&key.to_bytes()).as_bytes())?;
        Ok(key)
    }

    // Each identity persists its own denials. A different user's stale device
    // list must never restore a revoked grant, even after restarting the service.
    fn revocations(&self) -> Result<Revocations> {
        match fs::read(self.dir.join("revocations.json")) {
            Ok(data) => serde_json::from_slice(&data).context("已撤销授权列表损坏"),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Revocations::new()),
            Err(err) => Err(err).context("无法读取已撤销授权列表"),
        }
    }

    fn current_devices(&self) -> Result<(Vec<Device>, Revocations)> {
        let mut devices = self.device_records()?;
        let removed = self.revocations()?;
        devices.retain(|d| !d.revoked(&removed));
        Ok((devices, removed))
    }

    pub fn devices(&self) -> Result<Vec<Device>> {
        Ok(self.current_devices()?.0)
    }

    /// A controller with no remaining devices may still need to answer a
    /// previous peer's query. A fresh install need not start a responder.
    pub fn has_revocations(&self) -> Result<bool> {
        Ok(!self.revocations()?.is_empty())
    }

    pub(crate) fn peer_access(&self, id: EndpointId) -> Result<PeerAccess> {
        let (devices, removed) = self.current_devices()?;
        // Re-pairing supersedes the tombstone. Never reveal other identities.
        Ok(match devices.into_iter().find(|d| d.is(id)) {
            Some(device) => PeerAccess::Paired(device),
            None if removed.contains_key(&id.to_string()) => PeerAccess::Revoked,
            None => PeerAccess::Unknown,
        })
    }

    fn device_records(&self) -> Result<Vec<Device>> {
        let path = self.dir.join("devices.json");
        let text = match fs::read_to_string(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            result => result?,
        };
        let mut devices: Vec<Device> = serde_json::from_str(&text).context("设备列表文件已损坏")?;
        for d in &mut devices { d.name = clean_label(&d.name, 80); }
        Ok(devices)
    }

    /// 保存设备列表。调用方应持有 [`Self::lock`]，读到的列表和写回的之间不能被别人插进来。
    fn save_devices(&self, devices: &[Device]) -> Result<()> {
        let path = self.dir.join("devices.json");
        write_atomic(&path, serde_json::to_string_pretty(devices)?.as_bytes())
    }

    /// 修改数据文件前加的锁。命令行和图形界面可能同时运行，各自先读再改再写，
    /// 不加锁时后写的会把先写的覆盖掉。锁在返回的文件关闭时释放。
    pub(crate) fn lock(&self) -> Result<File> {
        let path = self.dir.join("store.lock");
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("无法打开 {}", path.display()))?;
        file.lock().with_context(|| format!("无法锁定 {}", path.display()))?;
        Ok(file)
    }

    /// 加入或更新一台只有一个身份的设备，返回实际保存的名字（重名时会加后缀）。
    pub fn add_device(&self, name: &str, id: EndpointId) -> Result<String> {
        self.add_paired(name, id, None, None)
    }

    /// 加入或更新一台设备：`id` 是对方的被控身份，`controller_id` 是对方的主控身份
    /// （和 `id` 相同或不知道时传 `None`），`known_host_id` 是告诉了对方的本机被控身份。
    /// 返回实际保存的名字（重名时会加后缀）。
    pub fn add_paired(
        &self,
        name: &str,
        id: EndpointId,
        controller_id: Option<EndpointId>,
        known_host_id: Option<EndpointId>,
    ) -> Result<String> {
        let controller_id = controller_id.filter(|c| *c != id);
        let _lock = self.lock()?;
        let mut devices = self.devices()?;
        // 同一台设备重新配对：按任一身份认出旧记录换掉
        devices.retain(|d| !d.is(id) && !controller_id.is_some_and(|c| d.is(c)));
        let name = clean_label(name, 72);
        let base = if name.trim().is_empty() { "device" } else { name.trim() };
        let unique = unique_name(&devices, base, None);
        // 明确的重新配对一定晚于这些身份之前的撤销，即使墙钟在撤销之后往回调过。
        let revoked = self.revocations()?;
        let last_revoked = std::iter::once(id).chain(controller_id)
            .filter_map(|i| revoked.get(&i.to_string()).copied()).max();
        let paired_at_ns = last_revoked.map_or(0, |at| at.saturating_add(1)).max(local_timestamp());
        devices.push(Device { name: unique.clone(), id, controller_id, known_host_id, paired_at_ns, platform: None, files: false });
        self.save_devices(&devices)?;
        Ok(unique)
    }

    /// 记下对方报告的系统（`id` 是它的任一身份）。返回是否有变化，没有这台设备时什么都不做。
    pub fn set_platform(&self, id: EndpointId, platform: Platform) -> Result<bool> {
        let _lock = self.lock()?;
        let mut devices = self.devices()?;
        let Some(device) = devices.iter_mut().find(|d| d.is(id) && d.platform != Some(platform)) else {
            return Ok(false);
        };
        device.platform = Some(platform);
        self.save_devices(&devices)?;
        Ok(true)
    }

    /// 记下对方支不支持传文件，其余同 [`Self::set_platform`]。
    pub fn set_files(&self, id: EndpointId, files: bool) -> Result<bool> {
        let _lock = self.lock()?;
        let mut devices = self.devices()?;
        let Some(device) = devices.iter_mut().find(|d| d.is(id) && d.files != files) else {
            return Ok(false);
        };
        device.files = files;
        self.save_devices(&devices)?;
        Ok(true)
    }

    /// 合并进给定的设备：同一台设备（按任一身份认出）换成新记录，没有的加上，列表里别的设备不动。
    /// 名字照传进来的存（不另加后缀）。返回列表是否有变化。
    pub fn upsert_devices(&self, devices: &[Device]) -> Result<bool> {
        if devices.is_empty() {
            return Ok(false);
        }
        let _lock = self.lock()?;
        let removed = self.revocations()?;
        let before = self.device_records()?;
        let mut after: Vec<_> = before.iter().filter(|d| !d.revoked(&removed)).cloned().collect();
        for incoming in devices {
            if incoming.revoked(&removed) { continue; }
            let mut d = incoming.clone();
            d.name = clean_label(&d.name, 80);
            let same = |old: &Device| old.is(d.id) || d.controller_id.is_some_and(|c| old.is(c));
            match after.iter().position(same) {
                Some(pos) => {
                    after[pos] = d.clone();
                    // 万一以前存成了两条（两个身份各一条），只留一条
                    let mut i = pos + 1;
                    while i < after.len() {
                        if same(&after[i]) {
                            after.remove(i);
                        } else {
                            i += 1;
                        }
                    }
                }
                None => after.push(d.clone()),
            }
        }
        if after == before {
            return Ok(false);
        }
        self.save_devices(&after)?;
        Ok(true)
    }

    /// 去掉给定身份（被控身份或主控身份都算）的设备，返回去掉了几台。撤销时间取收到时的本机时间。
    pub fn remove_devices(&self, ids: &[EndpointId]) -> Result<usize> {
        let ids: Vec<_> = ids.iter().map(|&id| (id, None)).collect();
        self.remove_devices_at(&ids)
    }

    /// 同 [`Self::remove_devices`]，每个身份可以带上用户取消配对的时间（[`timestamp_ns`]）。
    /// 带了时间时，配对时间晚于它的记录是之后才重新配对的（比如另一个账户），保留不删，
    /// 撤销请求离线排队、晚些才送到也不会误删新的配对。不带时间按收到时撤销。
    pub fn remove_devices_at(&self, ids: &[(EndpointId, Option<u64>)]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let _lock = self.lock()?;
        let mut devices = self.device_records()?;
        let before = devices.len();
        let mut revoked = self.revocations()?;
        let now = local_timestamp();
        // Persist the denial first. A crash between the two atomic writes
        // cannot reactivate an identity still present in devices.json.
        let mut deny = |id: EndpointId, cutoff: u64| {
            let stamp = revoked.entry(id.to_string()).or_default();
            *stamp = (*stamp).max(cutoff);
        };
        for &(id, at) in ids { deny(id, at.unwrap_or(now)); }
        devices.retain(|d| {
            let mut matched = ids.iter().filter(|(id, _)| d.is(*id)).map(|(_, at)| *at);
            let Some(first) = matched.next() else { return true };
            // 同一台设备的几个身份时间不一致时取最晚的；有一个不带时间就按收到时处理。
            let at = matched.fold(first, |a, b| a.zip(b).map(|(a, b)| a.max(b)));
            if at.is_some_and(|at| d.paired_at_ns > at) { return true; }
            let cutoff = at.unwrap_or(now).max(d.paired_at_ns);
            deny(d.id, cutoff);
            if let Some(id) = d.controller_id { deny(id, cutoff); }
            false
        });
        write_atomic(&self.dir.join("revocations.json"), &serde_json::to_vec_pretty(&revoked)?)?;
        let removed = before - devices.len();
        if removed > 0 {
            self.save_devices(&devices)?;
        }
        Ok(removed)
    }

    /// 修改一台已配对设备的备注名，返回实际保存的名字（与其他设备重名时会加后缀）。
    pub fn rename_device(&self, id: EndpointId, new_name: &str) -> Result<String> {
        let new_name = clean_label(new_name, 72);
        let base = new_name.trim();
        if base.is_empty() {
            bail!("设备名不能为空");
        }
        let _lock = self.lock()?;
        let mut devices = self.devices()?;
        let Some(pos) = devices.iter().position(|d| d.id == id) else {
            bail!("设备列表里找不到这台设备");
        };
        let unique = unique_name(&devices, base, Some(pos));
        devices[pos].name = unique.clone();
        self.save_devices(&devices)?;
        Ok(unique)
    }

    /// 按名字（不区分大小写）或设备 ID 前缀查找。
    pub fn find(&self, query: &str) -> Result<Device> {
        let query = query.trim();
        if query.is_empty() { bail!("设备名或 ID 不能为空"); }
        let devices = self.devices()?;
        if let Some(d) = devices.iter().find(|d| d.name.eq_ignore_ascii_case(query)) {
            return Ok(d.clone());
        }
        let matches: Vec<_> = devices
            .iter()
            .filter(|d| d.id.to_string().starts_with(&query.to_lowercase()))
            .collect();
        match matches.as_slice() {
            [d] => Ok((*d).clone()),
            [] => bail!("设备列表里没有 “{query}”，先用 pair 命令配对"),
            _ => bail!("“{query}” 匹配到多台设备，请写完整名字"),
        }
    }

    /// 已知完整的被控 ID 时只接受精确匹配。设备名、ID 前缀和主控身份不能替代它。
    pub fn paired_host(&self, id: EndpointId) -> Result<Device> {
        self.devices()?.into_iter().find(|d| d.id == id).context("此设备已取消配对")
    }

    /// 按身份查找（被控身份和主控身份都算）。
    pub fn find_by_id(&self, id: EndpointId) -> Result<Option<Device>> {
        Ok(self.devices()?.into_iter().find(|d| d.is(id)))
    }
}

/// 和别的设备重名（不区分大小写）时加后缀。`skip` 是正在改名的那一台。
fn unique_name(devices: &[Device], base: &str, skip: Option<usize>) -> String {
    let taken = |name: &str| devices.iter().enumerate().any(|(i, d)| Some(i) != skip && d.name.eq_ignore_ascii_case(name));
    let mut unique = base.to_string();
    let mut n = 2;
    while taken(&unique) {
        unique = format!("{base}-{n}");
        n += 1;
    }
    unique
}

/// 读取密钥文件，文件不存在时返回 `None`。
fn read_key(path: &Path) -> Result<Option<SecretKey>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("读不了 {}", path.display())),
    };
    let bytes = from_hex(text.trim()).context("密钥文件已损坏")?;
    let bytes: [u8; 32] = bytes.try_into().ok().context("密钥文件已损坏")?;
    Ok(Some(SecretKey::from_bytes(&bytes)))
}

/// 先写到临时文件并落盘，再改名替换目标文件。中途断电或崩溃时，目标文件要么是旧的，
/// 要么是新的，不会只写了一半。
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.tmp", to_hex(&SecretKey::generate().to_bytes()[..12])));
    let tmp = PathBuf::from(tmp);
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp).with_context(|| format!("无法写入 {}", tmp.display()))?;
    let result = (move || {
        file.write_all(data)?;
        file.sync_all()
    })().and_then(|_| fs::rename(&tmp, path));
    if result.is_err() { let _ = fs::remove_file(&tmp); }
    result.with_context(|| format!("无法写入 {}", path.display()))
}

/// Bound peer-controlled labels before they enter logs, approval prompts or storage.
pub(crate) fn clean_label(raw: &str, limit: usize) -> String {
    let text: String = raw.chars()
        .filter(|c| !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}'))
        .map(|c| if c.is_control() || c.is_whitespace() { ' ' } else { c })
        .take(limit).collect();
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn from_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 上次搬到一半（配对记录搬了，身份文件没搬）：这次接着搬完，旧目录留作备份。
    #[cfg(windows)]
    #[test]
    fn migration_resumes_after_a_partial_copy() {
        let root = std::env::temp_dir().join(format!("peerlink-migrate-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        // 文件名不分大小写，旧目录和新目录得放在不同的父目录下
        let (legacy, dir) = (root.join("Roaming").join("ggyc"), root.join("Local").join("GGYC"));
        fs::create_dir_all(legacy.join("logs")).unwrap();
        fs::write(legacy.join(SECRET_FILE), "key").unwrap();
        fs::write(legacy.join("devices.json"), "devices").unwrap();
        fs::write(legacy.join("logs").join("a.log"), "log").unwrap();
        // 新目录已经存在（不能直接改名），里面只有上次复制完的配对记录
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("devices.json"), "devices").unwrap();

        assert!(migrate_legacy_dir(&legacy, &dir));
        assert_eq!(fs::read_to_string(dir.join(SECRET_FILE)).unwrap(), "key");
        assert_eq!(fs::read_to_string(dir.join("logs").join("a.log")).unwrap(), "log");
        assert!(!legacy.exists());
        assert!(root.join("Roaming").join("ggyc.migrated").join(SECRET_FILE).exists());
        // 搬完以后不再动
        assert!(migrate_legacy_dir(&legacy, &dir));
        let _ = fs::remove_dir_all(&root);
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("peerlink-unit-{}-{name}", std::process::id()));
        fs::remove_dir_all(&dir).ok();
        dir
    }

    /// [`write_atomic`] 没改名成功的临时文件。名字带随机串，只能按后缀找。
    fn leftovers(dir: &Path) -> Vec<String> {
        fs::read_dir(dir).unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect()
    }

    #[test]
    fn empty_query_never_matches_the_only_device() {
        let dir = scratch("empty");
        let store = Store::at(dir.clone()).unwrap();
        let name = store.add_device(&format!("a\nb\u{202e}{}", "x".repeat(256)), SecretKey::generate().public()).unwrap();
        assert!(name.starts_with("a b") && name.len() <= 80);
        assert!(store.find(" \n").is_err());
        assert!(store.find("").is_err());
        assert_eq!(store.devices().unwrap().len(), 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn platform_is_remembered_and_unknown_systems_do_not_break_the_list() {
        let dir = scratch("platform");
        let store = Store::at(dir.clone()).unwrap();
        let (id, stranger) = (SecretKey::generate().public(), SecretKey::generate().public());
        store.add_device("phone", id).unwrap();
        assert!(!store.devices().unwrap()[0].controller_only(), "不知道系统时不能拦");
        assert!(store.set_platform(id, Platform::Android).unwrap());
        assert!(!store.set_platform(id, Platform::Android).unwrap(), "没变化不用再写");
        assert!(!store.set_platform(stranger, Platform::Android).unwrap());
        assert!(store.devices().unwrap()[0].controller_only());

        assert!(!store.devices().unwrap()[0].files, "没报告过就当不支持");
        assert!(store.set_files(id, true).unwrap() && !store.set_files(id, true).unwrap());
        assert!(store.devices().unwrap()[0].files);

        let path = dir.join("devices.json");
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains("\"android\""));
        fs::write(&path, saved.replace("\"android\"", "\"future-os\"")).unwrap();
        let devices = store.devices().unwrap();
        assert_eq!((devices.len(), devices[0].platform), (1, None));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn secret_key_is_stable() {
        let store = Store::at(scratch("key")).unwrap();
        let first = store.secret_key().unwrap().public();
        assert_eq!(store.secret_key().unwrap().public(), first);
        assert_eq!(leftovers(store.dir()), [""; 0]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(store.dir().join("secret.key")).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    /// 身份文件坏了只能报错：重新生成的话所有配对都会丢。
    #[test]
    fn damaged_secret_key_is_reported_and_left_alone() {
        let dir = scratch("bad-key");
        let store = Store::at(dir.clone()).unwrap();
        let good = to_hex(&SecretKey::generate().to_bytes());
        let cases: [&[u8]; 6] = [
            b"",
            &good.as_bytes()[..40],
            b"not a key",
            br#"{"key":"json"}"#,
            &[0xff, 0xfe, 0, 1],
            b"00112233",
        ];
        let path = dir.join("secret.key");
        for bad in cases {
            fs::write(&path, bad).unwrap();
            assert!(store.secret_key().is_err(), "{bad:?}");
            assert_eq!(fs::read(&path).unwrap(), bad);
        }
        let _ = fs::remove_dir_all(dir);
    }

    /// 设备列表、撤销列表坏了时，任何保存都要失败，不能把读不出的内容当成空列表写回去。
    #[test]
    fn damaged_lists_are_never_overwritten() {
        let dir = scratch("bad-lists");
        let store = Store::at(dir.clone()).unwrap();
        let (id, other) = (SecretKey::generate().public(), SecretKey::generate().public());
        store.add_device("pc", id).unwrap();
        store.remove_devices(&[other]).unwrap();
        let entry = store.devices().unwrap();
        for (file, wrong_types) in [
            ("devices.json", ["{}", r#"[{"name":1,"id":2}]"#]),
            ("revocations.json", ["[]", r#"{"id":"yesterday"}"#]),
        ] {
            let path = dir.join(file);
            let good = fs::read(&path).unwrap();
            let cases = [b"".as_slice(), &good[..good.len() / 2], b"not json", wrong_types[0].as_bytes(), wrong_types[1].as_bytes()];
            for bad in cases {
                fs::write(&path, bad).unwrap();
                let shown = String::from_utf8_lossy(bad);
                assert!(store.devices().is_err(), "{file}: {shown}");
                assert!(store.add_device("new", other).is_err(), "{file}: {shown}");
                assert!(store.set_platform(id, Platform::Windows).is_err(), "{file}: {shown}");
                assert!(store.set_files(id, true).is_err(), "{file}: {shown}");
                assert!(store.rename_device(id, "renamed").is_err(), "{file}: {shown}");
                assert!(store.upsert_devices(&entry).is_err(), "{file}: {shown}");
                assert!(store.remove_devices(&[id]).is_err(), "{file}: {shown}");
                assert_eq!(fs::read(&path).unwrap(), bad, "{file}: {shown}");
            }
            fs::write(&path, good).unwrap();
            assert_eq!(store.devices().unwrap(), entry);
        }
        let _ = fs::remove_dir_all(dir);
    }

    /// 两个 `Store`（相当于命令行和图形界面）同时加设备，谁也不能覆盖掉谁。
    #[test]
    fn concurrent_adds_are_not_lost() {
        let dir = scratch("concurrent");
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let store = Store::at(dir.clone()).unwrap();
                std::thread::spawn(move || {
                    for i in 0..10 {
                        store.add_device(&format!("d{t}-{i}"), SecretKey::generate().public()).unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let store = Store::at(dir).unwrap();
        assert_eq!(store.devices().unwrap().len(), 80);
        assert_eq!(leftovers(store.dir()), [""; 0]);
    }

    #[test]
    fn remove_by_full_id() {
        let store = Store::at(scratch("remove")).unwrap();
        let (a, b) = (SecretKey::generate().public(), SecretKey::generate().public());
        store.add_device("same", a).unwrap();
        assert_eq!(store.add_device("same", b).unwrap(), "same-2");
        assert_eq!(store.remove_devices(&[b]).unwrap(), 1);
        let left = store.devices().unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, a);
    }

    #[test]
    fn rename_device_updates_and_deduplicates() {
        let store = Store::at(scratch("rename")).unwrap();
        let (a, b) = (SecretKey::generate().public(), SecretKey::generate().public());
        store.add_device("desk", a).unwrap();
        store.add_device("laptop", b).unwrap();
        assert_eq!(store.rename_device(b, "书房主机").unwrap(), "书房主机");
        assert_eq!(store.find_by_id(b).unwrap().unwrap().name, "书房主机");
        // 和其他设备重名时自动加后缀
        assert_eq!(store.rename_device(b, "desk").unwrap(), "desk-2");
        assert!(store.rename_device(b, "   ").is_err());
    }

    /// 两个身份的设备：按任一身份都能找到；重新配对时按任一身份换掉旧记录。
    #[test]
    fn two_identity_devices() {
        let store = Store::at(scratch("two-ids")).unwrap();
        let (host, ctrl, host2) =
            (SecretKey::generate().public(), SecretKey::generate().public(), SecretKey::generate().public());
        store.add_paired("pc", host, Some(ctrl), None).unwrap();
        assert_eq!(store.find_by_id(ctrl).unwrap().unwrap().id, host);
        assert_eq!(store.find_by_id(host).unwrap().unwrap().controller_id, Some(ctrl));
        // 对方重装了服务，被控身份换了，主控身份没变
        store.add_paired("pc", host2, Some(ctrl), Some(host)).unwrap();
        let all = store.devices().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, host2);
        assert_eq!(all[0].known_host_id, Some(host));
        // 和被控身份相同的主控身份不另存
        store.add_paired("mac", ctrl, Some(ctrl), None).unwrap();
        assert_eq!(store.find("mac").unwrap().controller_id, None);
        // 旧格式（没有 controller_id）照样能读
        let old: Device = serde_json::from_str(&format!("{{\"name\":\"x\",\"id\":\"{host}\"}}")).unwrap();
        assert_eq!((old.id, old.controller_id), (host, None));
    }

    /// 合并同步：空列表什么都不动；已有的按身份换掉、别的设备保留；删除只删点名的。
    #[test]
    fn a_stale_user_snapshot_cannot_restore_a_revoked_grant() {
        let dir = scratch("replay");
        let machine = Store::at(dir.clone()).unwrap();
        let host = SecretKey::generate().public();
        let controller = SecretKey::generate().public();
        machine.add_paired("device", host, Some(controller), None).unwrap();
        let old = machine.devices().unwrap();
        let original = fs::read(dir.join("devices.json")).unwrap();
        assert_eq!(machine.remove_devices(&[controller]).unwrap(), 1);
        // Simulate an interrupted second write, then re-open as a new agent.
        fs::write(dir.join("devices.json"), original).unwrap();
        let machine = Store::at(dir).unwrap();
        assert!(machine.devices().unwrap().is_empty());
        machine.upsert_devices(&old).unwrap();
        assert!(machine.devices().unwrap().is_empty());
        let mut repaired = old.clone();
        repaired[0].paired_at_ns = machine.revocations().unwrap()[&host.to_string()] + 1;
        assert!(machine.upsert_devices(&repaired).unwrap());
        assert!(!machine.upsert_devices(&old).unwrap());
        assert_eq!(machine.devices().unwrap(), repaired);
    }

    /// 另一个账户在撤销送达之前重新配对：按取消配对的时间判断，新配对保留，旧快照仍挡住。
    #[test]
    fn a_late_revocation_keeps_a_newer_pairing() {
        let machine = Store::at(scratch("late-revoke")).unwrap();
        let host = SecretKey::generate().public();
        let controller = SecretKey::generate().public();
        let old = Device { name: "pc".into(), id: host, controller_id: Some(controller), known_host_id: None, paired_at_ns: 100, platform: None, files: false };
        let unpaired_at = 200;
        let newer = Device { paired_at_ns: 300, ..old.clone() };
        machine.upsert_devices(std::slice::from_ref(&newer)).unwrap();
        let ids = [(host, Some(unpaired_at)), (controller, Some(unpaired_at))];
        assert_eq!(machine.remove_devices_at(&ids).unwrap(), 0);
        assert_eq!(machine.devices().unwrap(), vec![newer.clone()]);
        // 取消配对之前的那份记录不能借旧快照回来盖掉新配对
        assert!(!machine.upsert_devices(std::slice::from_ref(&old)).unwrap());
        assert_eq!(machine.devices().unwrap(), vec![newer]);
        // 取消配对时间晚于配对时间的照常删
        let later = [(host, Some(400)), (controller, Some(400))];
        assert_eq!(machine.remove_devices_at(&later).unwrap(), 1);
        assert!(machine.devices().unwrap().is_empty());
    }

    /// 撤销之后墙钟往回调，再明确重新配对：新记录的配对时间仍晚于撤销，不会被过滤掉。
    #[test]
    fn re_pairing_after_a_clock_rollback_stays_paired() {
        let machine = Store::at(scratch("rollback")).unwrap();
        let host = SecretKey::generate().public();
        let controller = SecretKey::generate().public();
        machine.add_paired("pc", host, Some(controller), None).unwrap();
        let future = timestamp_ns() + 3_600_000_000_000;
        machine.remove_devices_at(&[(host, Some(future)), (controller, Some(future))]).unwrap();
        assert!(machine.devices().unwrap().is_empty());
        machine.add_paired("pc", host, Some(controller), None).unwrap();
        let devices = machine.devices().unwrap();
        assert_eq!(devices.len(), 1);
        assert!(devices[0].paired_at_ns > future);
    }

    #[test]
    fn upsert_and_remove_devices() {
        let store = Store::at(scratch("upsert")).unwrap();
        let (a, b, c, a_ctrl) = (
            SecretKey::generate().public(),
            SecretKey::generate().public(),
            SecretKey::generate().public(),
            SecretKey::generate().public(),
        );
        store.add_device("a", a).unwrap();
        store.add_device("b", b).unwrap();
        // 空列表（读失败、换了账号）不能清掉已有的设备
        assert!(!store.upsert_devices(&[]).unwrap());
        assert_eq!(store.devices().unwrap().len(), 2);

        let dev = |name: &str, id, controller_id| Device { name: name.into(), id, controller_id, known_host_id: None, paired_at_ns: 0, platform: None, files: false };
        // a 重新配对后多了主控身份、改了名，c 是新的；b 不在列表里也留着
        assert!(store.upsert_devices(&[dev("a2", a, Some(a_ctrl)), dev("c", c, None)]).unwrap());
        let all = store.devices().unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(store.find_by_id(a_ctrl).unwrap().unwrap().name, "a2");
        assert!(store.find_by_id(b).unwrap().is_some());
        // 同样的内容再来一次没有变化
        assert!(!store.upsert_devices(&[dev("c", c, None)]).unwrap());

        // 按主控身份也能删
        assert_eq!(store.remove_devices(&[a_ctrl]).unwrap(), 1);
        assert_eq!(store.remove_devices(&[a]).unwrap(), 0);
        assert_eq!(store.remove_devices(&[]).unwrap(), 0);
        let left: Vec<_> = store.devices().unwrap().into_iter().map(|d| d.id).collect();
        assert_eq!(left, vec![b, c]);
    }
}
