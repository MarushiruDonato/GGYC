//! Machine storage has one public file (host-id). Only SYSTEM and Administrators
//! may own the directory or write to its children. Do not adopt arbitrary links.
use super::wide;
use anyhow::{Context, Result, bail};
use std::{
    fs::File,
    mem::zeroed,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{ERROR_ALREADY_EXISTS, GetLastError, LocalFree},
    Security::{
        ACL,
        Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
            SE_FILE_OBJECT, SetSecurityInfo,
        },
        DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, GetSecurityDescriptorOwner,
        IsWellKnownSid, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
        PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, WinBuiltinAdministratorsSid,
        WinLocalSystemSid,
    },
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
        READ_CONTROL, WRITE_DAC, WRITE_OWNER,
    },
};

const DIR_SDDL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;;0x1000a0;;;BU)";
const PRIVATE_DIR_SDDL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
const SECRET_SDDL: &str = "O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)";
const HOST_ID_SDDL: &str = "O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FR;;;BU)";

/// 由 SDDL 解析出来的安全描述符，用完自动释放。
pub(crate) struct Descriptor(PSECURITY_DESCRIPTOR);

impl Drop for Descriptor {
    fn drop(&mut self) {
        unsafe {
            LocalFree(self.0);
        }
    }
}

impl Descriptor {
    pub(crate) fn parse(text: &str) -> Result<Self> {
        let mut sd = null_mut();
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide(text).as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                null_mut(),
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(Self(sd))
    }

    /// 创建系统对象时用的安全属性。指向本描述符，用的时候本对象要还在。
    pub(crate) fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn as_ptr(&self) -> PSECURITY_DESCRIPTOR {
        self.0
    }

    fn parts(&self) -> Result<(PSID, *mut ACL)> {
        unsafe {
            let (mut owner, mut dacl) = (null_mut(), null_mut());
            let (mut present, mut defaulted) = (0, 0);
            if GetSecurityDescriptorOwner(self.0, &mut owner, &mut defaulted) == 0
                || owner.is_null()
                || GetSecurityDescriptorDacl(self.0, &mut present, &mut dacl, &mut defaulted) == 0
                || present == 0
                || dacl.is_null()
            {
                bail!("权限描述缺少属主或访问列表");
            }
            Ok((owner, dacl))
        }
    }
}

fn trusted_owner(sid: PSID) -> bool {
    !sid.is_null()
        && unsafe {
            IsWellKnownSid(sid, WinLocalSystemSid) != 0
                || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0
        }
}

// Open the object itself (not its reparse target), deny rename while checking,
// and use this same handle for validation and ACL/owner updates.
fn secure(path: &Path, directory: bool, policy: &str, created_here: bool) -> Result<File> {
    let file = File::options()
        .access_mode(READ_CONTROL | WRITE_DAC | WRITE_OWNER | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .with_context(|| format!("无法验证 {}", path.display()))?;
    let handle = file.as_raw_handle();
    unsafe {
        let mut info: BY_HANDLE_FILE_INFORMATION = zeroed();
        if GetFileInformationByHandle(handle, &mut info) == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0) != directory
            || (!directory && info.nNumberOfLinks != 1)
        {
            bail!("拒绝使用链接或类型不符的服务文件 {}", path.display());
        }
        let mut owner = null_mut();
        let mut sd = null_mut();
        let err = GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut sd,
        );
        if err != 0 {
            bail!("读取 {} 的属主失败（错误 {err}）", path.display());
        }
        let _existing = Descriptor(sd);
        // A file just created by the elevated installer in the verified, locked
        // directory may initially belong to that administrator's personal SID.
        // Never accept such ownership for files found during the initial scan.
        if !trusted_owner(owner) && !(created_here && owned_by_installer(owner)) {
            bail!(
                "{} 不属于管理员组或系统，拒绝使用预建目录或文件",
                path.display()
            );
        }
        let policy = Descriptor::parse(policy)?;
        let (owner, dacl) = policy.parts()?;
        let err = SetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION
                | DACL_SECURITY_INFORMATION
                | PROTECTED_DACL_SECURITY_INFORMATION,
            owner,
            null_mut(),
            dacl,
            null(),
        );
        if err != 0 {
            bail!("设置 {} 的属主和权限失败（错误 {err}）", path.display());
        }
    }
    Ok(file)
}

fn owned_by_installer(owner: PSID) -> bool {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Security::{
            EqualSid, GetTokenInformation, SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER,
            TokenUser,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };
    if owner.is_null() || !media_win::input::is_elevated() {
        return false;
    }
    unsafe {
        let mut handle = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle) == 0 {
            return false;
        }
        let token = OwnedHandle::from_raw_handle(handle);
        #[repr(C)]
        struct User {
            token: TOKEN_USER,
            sid: [u8; SECURITY_MAX_SID_SIZE as usize],
        }
        let mut user: User = zeroed();
        let mut len = 0;
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            (&raw mut user).cast(),
            size_of::<User>() as u32,
            &mut len,
        ) != 0
            && !user.token.User.Sid.is_null()
            && EqualSid(owner, user.token.User.Sid) != 0
    }
}

/// 建一个只有 SYSTEM 和管理员组能访问、属主也是管理员组的新目录。权限在建立时就设好；
/// 已经有同名的返回 `AlreadyExists`。
pub(crate) fn create_private_dir(path: &Path) -> std::io::Result<()> {
    let sd = Descriptor::parse(PRIVATE_DIR_SDDL).map_err(std::io::Error::other)?;
    if unsafe { CreateDirectoryW(wide(&path.to_string_lossy()).as_ptr(), &sd.attributes()) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Keeps the verified directory open without delete sharing through initialization.
pub(super) struct MachineDir {
    _guard: File,
    path: std::path::PathBuf,
}

impl MachineDir {
    pub(super) fn protect_created_files(&self) -> Result<()> {
        for (name, policy) in [
            ("secret.key", SECRET_SDDL),
            ("host-id", HOST_ID_SDDL),
            ("store.lock", SECRET_SDDL),
        ] {
            let path = self.path.join(name);
            if name == "store.lock" && !path.try_exists()? {
                continue;
            }
            secure(&path, false, policy, true)?;
        }
        Ok(())
    }
}

fn protect_children(dir: &Path, depth: usize, in_logs: bool) -> Result<()> {
    if depth > 8 {
        bail!("服务目录层数异常");
    }
    for item in std::fs::read_dir(dir)? {
        let result = protect_child(&item?, depth, in_logs);
        // 服务只新建日志，不读里面已有的文件。用户在这里打包日志留下的文件不该让服务起不来。
        if !in_logs {
            result?;
        }
    }
    Ok(())
}

fn protect_child(item: &std::fs::DirEntry, depth: usize, in_logs: bool) -> Result<()> {
    let path = item.path();
    if item.file_type()?.is_dir() {
        let _guard = secure(&path, true, PRIVATE_DIR_SDDL, false)?;
        let logs = depth == 0 && item.file_name() == "logs";
        protect_children(&path, depth + 1, in_logs || logs)
    } else {
        let policy = if depth == 0 && item.file_name() == "host-id" {
            HOST_ID_SDDL
        } else {
            SECRET_SDDL
        };
        secure(&path, false, policy, false).map(drop)
    }
}

pub(super) fn prepare(dir: &Path) -> Result<MachineDir> {
    let sd = Descriptor::parse(DIR_SDDL)?;
    if unsafe { CreateDirectoryW(wide(&dir.to_string_lossy()).as_ptr(), &sd.attributes()) } == 0
        && unsafe { GetLastError() } != ERROR_ALREADY_EXISTS
    {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("无法创建 {}", dir.display()));
    }
    let guard = secure(dir, true, DIR_SDDL, false)?;
    protect_children(dir, 0, false)?;
    Ok(MachineDir {
        _guard: guard,
        path: dir.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_public_identifier_grants_read_access() {
        for policy in [DIR_SDDL, PRIVATE_DIR_SDDL, SECRET_SDDL, HOST_ID_SDDL] {
            let sd = Descriptor::parse(policy).unwrap();
            let (owner, acl) = sd.parts().unwrap();
            assert!(trusted_owner(owner));
            assert_eq!(
                unsafe { (*acl).AceCount },
                if [DIR_SDDL, HOST_ID_SDDL].contains(&policy) {
                    3
                } else {
                    2
                }
            );
        }
        assert!(!SECRET_SDDL.contains("BU"));
        assert!(!PRIVATE_DIR_SDDL.contains("BU"));
        assert!(!DIR_SDDL.contains("OICI;FR;;;BU"));
    }

    #[test]
    fn a_hard_link_cannot_be_adopted_as_a_machine_secret() {
        let root = std::env::temp_dir().join(format!("ggyc-acl-link-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let file = root.join("original");
        let link = root.join("other");
        std::fs::write(&file, b"test").unwrap();
        std::fs::hard_link(&file, &link).unwrap();
        let err = secure(&link, false, SECRET_SDDL, false).unwrap_err();
        assert!(err.to_string().contains("拒绝使用链接"), "{err:#}");
        assert_eq!(std::fs::read(&file).unwrap(), b"test");
        // 日志目录里有不合格的文件时跳过，别处照样拒绝
        assert!(protect_children(&root, 0, false).is_err());
        protect_children(&root, 1, true).unwrap();
        std::fs::remove_file(link).unwrap();
        std::fs::remove_file(file).unwrap();
        std::fs::remove_dir(root).unwrap();
    }
}
