//! 本机数据：设备身份密钥和已配对设备列表。

use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use iroh::{EndpointId, SecretKey};
use serde::{Deserialize, Serialize};

/// 一台已配对的设备。`id` 是对方的公钥，连接时由 TLS 握手验证。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Device {
    pub name: String,
    pub id: EndpointId,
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
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        }
        Ok(key)
    }

    pub fn devices(&self) -> Result<Vec<Device>> {
        let path = self.dir.join("devices.json");
        if !path.exists() {
            return Ok(Vec::new());
        }
        let text = fs::read_to_string(&path)?;
        serde_json::from_str(&text).context("设备列表文件已损坏")
    }

    /// 保存设备列表。调用方应持有 [`Self::lock`]，读到的列表和写回的之间不能被别人插进来。
    fn save_devices(&self, devices: &[Device]) -> Result<()> {
        let path = self.dir.join("devices.json");
        write_atomic(&path, serde_json::to_string_pretty(devices)?.as_bytes())
    }

    /// 修改数据文件前加的锁。命令行和图形界面可能同时运行，各自先读再改再写，
    /// 不加锁时后写的会把先写的覆盖掉。锁在返回的文件关闭时释放。
    fn lock(&self) -> Result<File> {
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

    /// 加入或更新一台设备，返回实际保存的名字（重名时会加后缀）。
    pub fn add_device(&self, name: &str, id: EndpointId) -> Result<String> {
        let _lock = self.lock()?;
        let mut devices = self.devices()?;
        devices.retain(|d| d.id != id);
        let base = if name.trim().is_empty() { "device" } else { name.trim() };
        let mut unique = base.to_string();
        let mut n = 2;
        while devices.iter().any(|d| d.name.eq_ignore_ascii_case(&unique)) {
            unique = format!("{base}-{n}");
            n += 1;
        }
        devices.push(Device { name: unique.clone(), id });
        self.save_devices(&devices)?;
        Ok(unique)
    }

    pub fn remove_device(&self, query: &str) -> Result<Device> {
        let _lock = self.lock()?;
        let target = self.find(query)?;
        let mut devices = self.devices()?;
        devices.retain(|d| d.id != target.id);
        self.save_devices(&devices)?;
        Ok(target)
    }

    /// 修改一台已配对设备的备注名，返回实际保存的名字（与其他设备重名时会加后缀）。
    pub fn rename_device(&self, id: EndpointId, new_name: &str) -> Result<String> {
        let base = new_name.trim();
        if base.is_empty() {
            bail!("设备名不能为空");
        }
        let _lock = self.lock()?;
        let mut devices = self.devices()?;
        let Some(pos) = devices.iter().position(|d| d.id == id) else {
            bail!("设备列表里找不到这台设备");
        };
        let mut unique = base.to_string();
        let mut n = 2;
        while devices
            .iter()
            .enumerate()
            .any(|(i, d)| i != pos && d.name.eq_ignore_ascii_case(&unique))
        {
            unique = format!("{base}-{n}");
            n += 1;
        }
        devices[pos].name = unique.clone();
        self.save_devices(&devices)?;
        Ok(unique)
    }

    /// 按名字（不区分大小写）或设备 ID 前缀查找。
    pub fn find(&self, query: &str) -> Result<Device> {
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

    pub fn find_by_id(&self, id: EndpointId) -> Result<Option<Device>> {
        Ok(self.devices()?.into_iter().find(|d| d.id == id))
    }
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
fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut file = File::create(&tmp).with_context(|| format!("无法写入 {}", tmp.display()))?;
    file.write_all(data)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path).with_context(|| format!("无法写入 {}", path.display()))?;
    Ok(())
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn from_hex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 || !s.is_ascii() {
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

    #[test]
    fn secret_key_is_stable() {
        let store = Store::at(scratch("key")).unwrap();
        let first = store.secret_key().unwrap().public();
        assert_eq!(store.secret_key().unwrap().public(), first);
        assert!(!store.dir().join("secret.key.tmp").exists());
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
        assert!(!store.dir().join("devices.json.tmp").exists());
    }

    #[test]
    fn remove_by_full_id() {
        let store = Store::at(scratch("remove")).unwrap();
        let (a, b) = (SecretKey::generate().public(), SecretKey::generate().public());
        store.add_device("same", a).unwrap();
        assert_eq!(store.add_device("same", b).unwrap(), "same-2");
        assert_eq!(store.remove_device(&b.to_string()).unwrap().id, b);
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
}
