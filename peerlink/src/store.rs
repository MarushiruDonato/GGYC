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

#[derive(Clone)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// 数据目录默认在系统配置目录下的 `ggyc`，可用环境变量 `GGYC_HOME` 覆盖
    /// （方便在同一台机器上模拟两台设备）。
    pub fn open() -> Result<Self> {
        let dir = match std::env::var_os("GGYC_HOME") {
            Some(p) => PathBuf::from(p),
            None => dirs::config_dir()
                .context("找不到系统配置目录")?
                .join("ggyc"),
        };
        Self::at(dir)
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

fn from_hex(s: &str) -> Option<Vec<u8>> {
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
