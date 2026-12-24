//! Windows 文件操作的权限边界。只在当前同步调用内借用普通用户令牌。
//! 不把它跨过 await，也不把一次权限探测当成以后可以写入的凭据。

use std::{
    cell::Cell,
    fs::{File, OpenOptions},
    io,
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Component, Path, Prefix},
    ptr::{null, null_mut},
    sync::Arc,
    time::{Duration, Instant},
};

use parking_lot::Mutex;
use windows_sys::Win32::{
    Foundation::{ERROR_NO_TOKEN, ERROR_SHARING_VIOLATION, INVALID_HANDLE_VALUE},
    Security::{
        CheckTokenMembership, CreateRestrictedToken, CreateWellKnownSid, DISABLE_MAX_PRIVILEGE, DuplicateTokenEx,
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, IsTokenRestricted, LUA_TOKEN, RevertToSelf, SECURITY_MAX_SID_SIZE, SecurityImpersonation,
        SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_DUPLICATE, TOKEN_ELEVATION, TOKEN_ELEVATION_TYPE,
        TOKEN_IMPERSONATE, TOKEN_INFORMATION_CLASS, TOKEN_LINKED_TOKEN, TOKEN_MANDATORY_LABEL, TOKEN_OWNER, TOKEN_QUERY,
        TOKEN_STATISTICS, TOKEN_USER, TokenElevation, TokenElevationType, TokenElevationTypeFull,
        TokenElevationTypeLimited, TokenImpersonation, TokenImpersonationLevel, TokenIntegrityLevel, TokenIsAppContainer,
        TokenLinkedToken, TokenOwner, TokenStatistics, TokenUser, WELL_KNOWN_SID_TYPE, WinBuiltinAdministratorsSid,
        WinMediumLabelSid,
    },
    Storage::FileSystem::{FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY, FILE_FLAG_BACKUP_SEMANTICS, GetFinalPathNameByHandleW, QueryDosDeviceW, VOLUME_NAME_NT},
    System::{
        Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS},
        Threading::{
            GetCurrentProcess, GetCurrentThread, OpenProcess, OpenProcessToken, OpenThreadToken,
            PROCESS_QUERY_LIMITED_INFORMATION, SetThreadToken,
        },
    },
};

use crate::DirAccess;

const SECURITY_MANDATORY_MEDIUM_RID: u32 = 0x2000;
const SECURITY_MANDATORY_MEDIUM_PLUS_RID: u32 = 0x2100;

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

fn process_token(rights: u32) -> io::Result<OwnedHandle> {
    let mut token = null_mut();
    unsafe {
        check(OpenProcessToken(GetCurrentProcess(), rights, &mut token))?;
        Ok(OwnedHandle::from_raw_handle(token))
    }
}

/// 当前线程模拟的身份，没有模拟时为空。
fn thread_token() -> io::Result<Option<OwnedHandle>> {
    let mut token = null_mut();
    if unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) } != 0 {
        return Ok(Some(unsafe { OwnedHandle::from_raw_handle(token) }));
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(ERROR_NO_TOKEN as i32) { Ok(None) } else { Err(err) }
}

fn query<T: Default>(token: &OwnedHandle, class: TOKEN_INFORMATION_CLASS) -> io::Result<T> {
    let mut value = T::default();
    let mut len = 0;
    unsafe {
        check(GetTokenInformation(
            token.as_raw_handle(), class, (&mut value as *mut T).cast(), size_of::<T>() as u32, &mut len,
        ))?;
    }
    Ok(value)
}

/// 带 SID 的信息里，指针指向缓冲区自己，所以放在堆上，返回后不会失效。
fn query_block(token: &OwnedHandle, class: TOKEN_INFORMATION_CLASS) -> io::Result<Box<[u64; 32]>> {
    let mut block = Box::new([0u64; 32]);
    let mut len = 0;
    unsafe {
        check(GetTokenInformation(
            token.as_raw_handle(), class, block.as_mut_ptr().cast(), size_of_val(&*block) as u32, &mut len,
        ))?;
    }
    Ok(block)
}

fn elevated(token: &OwnedHandle) -> io::Result<bool> {
    query::<TOKEN_ELEVATION>(token, TokenElevation).map(|info| info.TokenIsElevated != 0)
}

fn well_known(kind: WELL_KNOWN_SID_TYPE) -> io::Result<[u32; SECURITY_MAX_SID_SIZE as usize / 4]> {
    let mut sid = [0u32; SECURITY_MAX_SID_SIZE as usize / 4];
    let mut len = size_of_val(&sid) as u32;
    unsafe { check(CreateWellKnownSid(kind, null_mut(), sid.as_mut_ptr().cast(), &mut len))? };
    Ok(sid)
}

fn integrity(token: &OwnedHandle) -> io::Result<u32> {
    let label = query_block(token, TokenIntegrityLevel)?;
    unsafe {
        let sid = (*label.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        Ok(*GetSidSubAuthority(sid, u32::from(*GetSidSubAuthorityCount(sid)) - 1))
    }
}

/// 核对线程令牌真的能用来访问文件、又没有管理员权限。
///
/// 只看切换身份的返回值不够：“识别”级别的令牌也能切换成功，之后每次打开文件才报错；
/// 权限不够模拟时，系统还会悄悄把令牌降到这个级别。
fn verify(token: &OwnedHandle) -> io::Result<()> {
    let level: i32 = query(token, TokenImpersonationLevel)?;
    let mut admins = well_known(WinBuiltinAdministratorsSid)?;
    let mut admin = 0;
    unsafe { check(CheckTokenMembership(token.as_raw_handle(), admins.as_mut_ptr().cast(), &mut admin))? };
    let integrity = integrity(token)?;
    if level < SecurityImpersonation || admin != 0 || integrity > SECURITY_MANDATORY_MEDIUM_PLUS_RID {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

/// 普通用户的身份，和它是不是真正的普通登录会话。
struct User {
    token: OwnedHandle,
    /// 用户平时的登录会话：映射的网络盘、网络共享的登录都在里面
    genuine: bool,
}

fn statistics(token: &OwnedHandle) -> io::Result<(u32, i32)> {
    let id = query::<TOKEN_STATISTICS>(token, TokenStatistics)?.AuthenticationId;
    Ok((id.LowPart, id.HighPart))
}

/// UAC 给同一账号另开的普通登录会话。只能用来识别，拿不到能访问文件的令牌。
fn ordinary_session(own: &OwnedHandle) -> io::Result<Option<(u32, i32)>> {
    if query::<TOKEN_ELEVATION_TYPE>(own, TokenElevationType)? != TokenElevationTypeFull {
        return Ok(None);
    }
    let pair: TOKEN_LINKED_TOKEN = query(own, TokenLinkedToken)?;
    statistics(&unsafe { OwnedHandle::from_raw_handle(pair.LinkedToken) }).map(Some)
}

/// 向普通登录会话里正在运行的程序借一个令牌，优先资源管理器。
///
/// 光从自己的令牌里去掉管理员组不够：登录会话还是管理员的，经 `\\localhost\C$` 访问本机时，
/// 系统按登录会话重新给出全部权限。
fn session_token(session: (u32, i32)) -> io::Result<OwnedHandle> {
    let mut found: Vec<(bool, u32)> = Vec::new();
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let snapshot = OwnedHandle::from_raw_handle(snapshot);
        let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = Process32FirstW(snapshot.as_raw_handle(), &mut entry);
        while more != 0 {
            let name = String::from_utf16_lossy(&entry.szExeFile);
            found.push((!name.trim_end_matches('\0').eq_ignore_ascii_case("explorer.exe"), entry.th32ProcessID));
            more = Process32NextW(snapshot.as_raw_handle(), &mut entry);
        }
    }
    found.sort_unstable();
    found.into_iter().find_map(|(_, pid)| borrow_token(pid, session)).ok_or_else(|| io::ErrorKind::NotFound.into())
}

/// 只借没有另外受限的：浏览器沙盒之类的进程也在这个会话里，但它们连用户自己的文件都打不开。
fn borrow_token(pid: u32, session: (u32, i32)) -> Option<OwnedHandle> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let process = OwnedHandle::from_raw_handle(process);
        let mut token = null_mut();
        check(OpenProcessToken(process.as_raw_handle(), TOKEN_QUERY | TOKEN_DUPLICATE, &mut token)).ok()?;
        let token = OwnedHandle::from_raw_handle(token);
        let plain = statistics(&token).ok()? == session
            && query::<TOKEN_ELEVATION_TYPE>(&token, TokenElevationType).ok()? == TokenElevationTypeLimited
            && query::<u32>(&token, TokenIsAppContainer).ok()? == 0
            && IsTokenRestricted(token.as_raw_handle()) == 0
            && integrity(&token).ok()? == SECURITY_MANDATORY_MEDIUM_RID;
        if plain { impersonation(&token, TOKEN_QUERY | TOKEN_IMPERSONATE).ok() } else { None }
    }
}

fn impersonation(token: &OwnedHandle, rights: u32) -> io::Result<OwnedHandle> {
    let mut copy = null_mut();
    unsafe {
        check(DuplicateTokenEx(token.as_raw_handle(), rights, null(), SecurityImpersonation, TokenImpersonation, &mut copy))?;
        Ok(OwnedHandle::from_raw_handle(copy))
    }
}

/// 没有普通登录会话可借时（关闭了 UAC、内置管理员账号）：去掉本进程令牌里的管理员权限。
///
/// 登录会话仍是管理员的，经本机共享绕回来又会恢复全部权限，所以用它时不能改网络位置，见 `check_local`。
fn lowered() -> io::Result<User> {
    unsafe {
        let own = process_token(TOKEN_QUERY | TOKEN_DUPLICATE)?;
        let mut filtered = null_mut();
        check(CreateRestrictedToken(
            own.as_raw_handle(), LUA_TOKEN | DISABLE_MAX_PRIVILEGE, 0, null(), 0, null(), 0, null(), &mut filtered,
        ))?;
        let token = impersonation(&OwnedHandle::from_raw_handle(filtered), TOKEN_QUERY | TOKEN_IMPERSONATE | TOKEN_ADJUST_DEFAULT)?;
        let mut medium = well_known(WinMediumLabelSid)?;
        let mut label = TOKEN_MANDATORY_LABEL::default();
        label.Label.Sid = medium.as_mut_ptr().cast();
        label.Label.Attributes = 0x20; // SE_GROUP_INTEGRITY
        check(SetTokenInformation(
            token.as_raw_handle(), TokenIntegrityLevel, (&label as *const TOKEN_MANDATORY_LABEL).cast(), size_of_val(&label) as u32,
        ))?;
        // 新建的文件归用户本人，不归管理员组
        let user = query_block(&token, TokenUser)?;
        let owner = TOKEN_OWNER { Owner: (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        check(SetTokenInformation(
            token.as_raw_handle(), TokenOwner, (&owner as *const TOKEN_OWNER).cast(), size_of_val(&owner) as u32,
        ))?;
        Ok(User { token, genuine: false })
    }
}

/// 有普通登录会话、只是暂时借不到令牌时，隔这么久再找一次。
const RETRY: Duration = Duration::from_secs(10);

/// 本进程对应的普通用户。每次操作都要用，找到后一直留着。
fn user() -> io::Result<Arc<User>> {
    static USER: Mutex<Option<(Arc<User>, Option<Instant>)>> = Mutex::new(None);
    let mut cached = USER.lock();
    if let Some((user, until)) = &*cached
        && until.is_none_or(|t| Instant::now() < t)
    {
        return Ok(user.clone());
    }
    let session = ordinary_session(&process_token(TOKEN_QUERY)?)?;
    let user = match session.map(session_token) {
        Some(Ok(token)) => User { token, genuine: true },
        _ => lowered()?,
    };
    let until = (session.is_some() && !user.genuine).then(|| Instant::now() + RETRY);
    let user = Arc::new(user);
    *cached = Some((user.clone(), until));
    Ok(user)
}

thread_local! {
    /// 当前线程用的是 `lowered` 的身份，只能改本机磁盘。
    static LOCAL_ONLY: Cell<bool> = const { Cell::new(false) };
}

struct Revert;

impl Drop for Revert {
    fn drop(&mut self) {
        if unsafe { RevertToSelf() } == 0 {
            // 令牌状态不明的线程不能交还线程池。
            std::process::abort();
        }
        LOCAL_ONLY.set(false);
    }
}

fn impersonate(user: &User) -> io::Result<Revert> {
    check(unsafe { SetThreadToken(null(), user.token.as_raw_handle()) })?;
    let guard = Revert;
    LOCAL_ONLY.set(!user.genuine);
    verify(&thread_token()?.ok_or(io::ErrorKind::PermissionDenied)?)?;
    Ok(guard)
}

/// 普通进程沿用本身的权限。取令牌、核实权限、切换身份任一步失败都不能以管理员身份继续。
pub(super) fn ordinary<T>(work: impl FnOnce() -> T) -> io::Result<T> {
    if let Some(token) = thread_token()? {
        // 允许嵌套调用，不改变已有的线程身份。
        verify(&token)?;
        return Ok(work());
    }
    if !elevated(&process_token(TOKEN_QUERY)?)? {
        return Ok(work());
    }
    let _guard = impersonate(&*user()?)?;
    Ok(work())
}

/// 读取用进程自己的权限，网络位置除外：映射的盘符和共享的登录都属于用户平时的登录会话，
/// 管理员会话里看不到；对网络上的电脑来说，本机的管理员权限也没有意义。
pub(super) fn reading<T>(path: &Path, work: impl FnOnce() -> T) -> T {
    let as_user = || -> io::Result<Option<Revert>> {
        if thread_token()?.is_some() || !elevated(&process_token(TOKEN_QUERY)?)? {
            return Ok(None);
        }
        let network = match path.components().next() {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                Prefix::UNC(..) => true,
                Prefix::Disk(letter) => !drive_exists(letter),
                _ => false,
            },
            _ => false,
        };
        if !network {
            return Ok(None);
        }
        let user = user()?;
        if user.genuine { impersonate(&user).map(Some) } else { Ok(None) }
    };
    let _guard = as_user().unwrap_or_default();
    work()
}

/// 当前身份的登录会话里有没有这个盘符。只查名字，不访问磁盘或网络。
pub(super) fn drive_exists(letter: u8) -> bool {
    let name = [u16::from(letter), u16::from(b':'), 0];
    let mut target = [0u16; 1024];
    unsafe { QueryDosDeviceW(name.as_ptr(), target.as_mut_ptr(), target.len() as u32) != 0 }
}

/// 打开后的真实位置在不在网络上。映射的盘符、指向共享的链接都算，查不出来的也算。
fn on_network(file: &File) -> bool {
    let mut name = [0u16; 1024];
    let len = unsafe {
        GetFinalPathNameByHandleW(file.as_raw_handle(), name.as_mut_ptr(), name.len() as u32, VOLUME_NAME_NT)
    };
    // 放不下时返回需要的长度，内容不可用
    let mut size = len as usize;
    let mut long = Vec::new();
    if size >= name.len() {
        long.resize(size + 1, 0);
        size = unsafe {
            GetFinalPathNameByHandleW(file.as_raw_handle(), long.as_mut_ptr(), long.len() as u32, VOLUME_NAME_NT)
        } as usize;
    }
    let name = if long.is_empty() { &name[..] } else { &long[..] };
    size == 0 || size >= name.len() || {
        let name = String::from_utf16_lossy(&name[..size]).to_ascii_lowercase();
        !name.starts_with(r"\device\") || name.starts_with(r"\device\mup\") || name.starts_with(r"\device\lanmanredirector\")
    }
}

/// 修改 `path` 或在它下面新建之前调用，`path` 可以还不存在。只限制 `lowered` 的身份，
/// 在网络上时报 `Unsupported`。
pub(super) fn check_local(path: &Path) -> io::Result<()> {
    if !LOCAL_ONLY.get() {
        return Ok(());
    }
    for dir in path.ancestors() {
        match OpenOptions::new().access_mode(0).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(dir) {
            Ok(dir) if on_network(&dir) => break,
            Ok(_) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Err(io::ErrorKind::Unsupported.into())
}

/// 用普通令牌打开现有目录，请求添加文件/子目录权限。不会试写、建临时文件或改 ACL。
/// 这里和下面的目录检查都在 ordinary 内执行。
pub(super) fn directory(path: &Path) -> DirAccess {
    if check_local(path).is_err() {
        return DirAccess::default();
    }
    let can = |mask| match OpenOptions::new().access_mode(mask).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(path) {
        Ok(_) => true,
        // 系统先查权限再查占用。别的程序占着文件夹时，仍能在里面新建和删除
        Err(e) => e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32),
    };
    if can(FILE_ADD_FILE | FILE_ADD_SUBDIRECTORY) {
        DirAccess::WRITABLE
    } else {
        DirAccess { files: can(FILE_ADD_FILE), folders: can(FILE_ADD_SUBDIRECTORY) }
    }
}

#[cfg(test)]
mod tests {
    use std::os::windows::ffi::OsStrExt;

    use windows_sys::Win32::Security::{
        EqualSid, GetFileSecurityW, GetSecurityDescriptorOwner, OWNER_SECURITY_INFORMATION,
    };

    use super::*;

    /// 每个用例用独立线程，从进程身份开始。
    fn on_fresh_thread(f: impl FnOnce() + Send + 'static) {
        std::thread::spawn(|| {
            assert!(thread_token().unwrap().is_none());
            f();
            assert!(thread_token().unwrap().is_none());
        }).join().unwrap();
    }

    fn check_ordinary() {
        verify(&thread_token().unwrap().expect("impersonating")).unwrap();
    }

    #[test]
    fn nested_work_preserves_the_outer_token_and_restores_the_thread_after_errors() {
        on_fresh_thread(|| {
            // 普通用户运行测试时也要走一次实际的降权、模拟与还原
            let _guard = impersonate(&lowered().unwrap()).unwrap();
            check_ordinary();
            let nested = ordinary(|| {
                check_ordinary();
                Err::<(), _>(io::ErrorKind::AlreadyExists)
            }).unwrap();
            assert_eq!(nested, Err(io::ErrorKind::AlreadyExists));
            check_ordinary();
        });
    }

    #[test]
    fn the_lowered_token_reads_and_writes_files_as_the_user() {
        on_fresh_thread(|| {
            let path = std::env::temp_dir().join(format!("ggyc-lowered-{}", std::process::id()));
            {
                let _guard = impersonate(&lowered().unwrap()).unwrap();
                std::fs::write(&path, b"x").unwrap();
                assert_eq!(std::fs::read(&path).unwrap(), b"x");
                let system = std::env::var("SystemRoot").unwrap();
                assert!(directory(Path::new(&system)).read_only());
                assert!(!directory(&std::env::temp_dir()).read_only());
            }
            let wide: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            let user = query_block(&process_token(TOKEN_QUERY).unwrap(), TokenUser).unwrap();
            let mut security = [0u64; 64];
            unsafe {
                let (mut len, mut owner, mut defaulted) = (0, null_mut(), 0);
                let sd = security.as_mut_ptr().cast();
                check(GetFileSecurityW(wide.as_ptr(), OWNER_SECURITY_INFORMATION, sd, size_of::<[u64; 64]>() as u32, &mut len)).unwrap();
                check(GetSecurityDescriptorOwner(sd, &mut owner, &mut defaulted)).unwrap();
                assert_ne!(EqualSid(owner, (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid), 0, "the file belongs to the user");
            }
            std::fs::remove_file(path).unwrap();
        });
    }

    /// 系统给的配对令牌能切换成功，却打不开任何文件，不能当成已经降权。
    #[test]
    fn identification_tokens_are_refused() {
        on_fresh_thread(|| {
            let own = process_token(TOKEN_QUERY).unwrap();
            let mut pair = TOKEN_LINKED_TOKEN::default();
            let mut len = 0;
            let ok = unsafe {
                GetTokenInformation(
                    own.as_raw_handle(), TokenLinkedToken, (&mut pair as *mut TOKEN_LINKED_TOKEN).cast(),
                    size_of::<TOKEN_LINKED_TOKEN>() as u32, &mut len,
                )
            };
            // 没有启用 UAC 的账号没有配对令牌
            if ok != 0 {
                let token = unsafe { OwnedHandle::from_raw_handle(pair.LinkedToken) };
                assert!(impersonate(&User { token, genuine: true }).is_err());
            }
        });
    }

    /// 从普通登录会话里正在运行的程序借令牌，用它访问本机共享也不会恢复管理员权限。
    #[test]
    fn a_borrowed_token_belongs_to_the_ordinary_logon_session() {
        on_fresh_thread(|| {
            let own = process_token(TOKEN_QUERY).unwrap();
            let kind: TOKEN_ELEVATION_TYPE = query(&own, TokenElevationType).unwrap();
            let session = match ordinary_session(&own).unwrap() {
                Some(session) => session,
                None if kind == TokenElevationTypeLimited => statistics(&own).unwrap(),
                // 关闭了 UAC，没有普通登录会话
                None => return,
            };
            let token = session_token(session).unwrap();
            let _guard = impersonate(&User { token, genuine: true }).unwrap();
            assert_eq!(statistics(&thread_token().unwrap().unwrap()).unwrap(), session);
            check_ordinary();
            assert!(directory(Path::new(r"\\localhost\C$\Windows")).read_only());
            assert!(!directory(&std::env::temp_dir()).read_only());
        });
    }

    #[test]
    fn the_lowered_token_cannot_change_anything_through_a_share() {
        let here = env!("CARGO_MANIFEST_DIR");
        let share = format!(r"\\localhost\{}$\{}", &here[..1], &here[3..]);
        on_fresh_thread(move || {
            let (here, share) = (Path::new(here), Path::new(&share));
            if directory(share).read_only() {
                eprintln!("{} is not reachable, nothing to compare with", share.display());
            }
            check_local(share).unwrap();
            let _guard = impersonate(&lowered().unwrap()).unwrap();
            assert!(!directory(here).read_only());
            check_local(&here.join("not-there").join("x")).unwrap();
            assert!(directory(share).read_only());
            assert!(check_local(share).is_err());
            assert!(check_local(&share.join("not-there").join("x")).is_err());
        });
    }

    #[test]
    fn a_folder_held_by_another_program_is_still_judged_by_its_permissions() {
        let hold = |path: &Path| OpenOptions::new().read(true).share_mode(1).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(path).unwrap();
        let path = std::env::temp_dir().join(format!("ggyc-held-{}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        let held = hold(&path);
        assert_eq!(directory(&path), DirAccess::WRITABLE);
        drop(held);
        std::fs::remove_dir(path).unwrap();
        on_fresh_thread(move || {
            let system = Path::new(&std::env::var("SystemRoot").unwrap()).join("Web");
            let _held = hold(&system);
            assert!(ordinary(|| directory(&system)).unwrap().read_only());
        });
    }

    /// 管理员身份跑时才走实际降权的路径。
    #[test]
    fn ordinary_work_never_has_administrator_rights() {
        on_fresh_thread(|| {
            let (local, share) = ordinary(|| {
                let system = std::env::var("SystemRoot").unwrap();
                (directory(Path::new(&system)), directory(Path::new(r"\\localhost\C$\Windows")))
            }).unwrap();
            assert!(local.read_only() && share.read_only());
            let raised = elevated(&process_token(TOKEN_QUERY).unwrap()).unwrap();
            eprintln!("elevated={raised} genuine={}", raised && user().unwrap().genuine);
            assert_eq!(directory(Path::new(r"C:\Windows")).read_only(), !raised);
        });
    }
}
