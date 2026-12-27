//! 只改测试专用临时目录里的 ACL。普通和管理员进程都要通过，后者还会走实际降权路径。

use std::{
    os::windows::ffi::OsStrExt,
    ptr::null_mut,
    sync::atomic::AtomicI32,
};

use file_transfer::{
    DirAccess, Failure,
    fs::{self, READ_ONLY},
    proto::{FileInfo, Policy, Target},
};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        DACL_SECURITY_INFORMATION, GetFileSecurityW, PROTECTED_DACL_SECURITY_INFORMATION, SetFileSecurityW,
    },
};

use super::*;

struct TestAcl {
    path: Vec<u16>,
    original: Vec<u64>,
}

impl TestAcl {
    /// 管理员完全控制，普通用户只拥有 rights。只作用于本项，子目录可有不同权限。
    fn set(path: &Path, rights: &str) -> Self {
        let path: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let user = if rights.is_empty() { String::new() } else { format!("(A;;{rights};;;AU)") };
        let sddl: Vec<_> = format!("D:P(A;;FA;;;SY)(A;;FA;;;BA){user}").encode_utf16().chain(Some(0)).collect();
        unsafe {
            let mut len = 0;
            GetFileSecurityW(path.as_ptr(), DACL_SECURITY_INFORMATION, null_mut(), 0, &mut len);
            let mut original = vec![0u64; (len as usize).div_ceil(8)];
            assert_ne!(GetFileSecurityW(
                path.as_ptr(), DACL_SECURITY_INFORMATION, original.as_mut_ptr().cast(), len, &mut len,
            ), 0);
            let guard = Self { path, original };
            let mut sd = null_mut();
            assert_ne!(ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, null_mut()), 0);
            let ok = SetFileSecurityW(guard.path.as_ptr(), DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION, sd);
            LocalFree(sd);
            assert_ne!(ok, 0);
            guard
        }
    }
}

impl Drop for TestAcl {
    fn drop(&mut self) {
        let ok = unsafe { SetFileSecurityW(self.path.as_ptr(), DACL_SECURITY_INFORMATION, self.original.as_mut_ptr().cast()) };
        assert_ne!(ok, 0, "restore the test directory's ACL");
    }
}

fn denied(e: Failure) {
    assert_eq!(e.code, Code::Denied, "{e:?}");
    assert!(e.message.contains(READ_ONLY), "{e:?}");
}

fn target(dir: &Path, name: &str) -> Target {
    Target {
        dir: dir.to_str().unwrap().into(), rel: name.into(), part: "temp".into(),
        policy: Policy::Overwrite, resumed: false,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn read_only_parent_allows_copying_out_and_writing_inside_a_writable_child() {
    let dir = Dir::new();
    let (locked, child, dest) = (dir.sub("限定"), dir.sub("限定/开放"), dir.sub("普通"));
    let (root, open, out) = (locked.to_str().unwrap(), child.to_str().unwrap(), dest.to_str().unwrap());
    let file = locked.join("样品.txt");
    std::fs::write(&file, b"fixture").unwrap();
    let _acl = TestAcl::set(&locked, "FRFX");
    let remote = Peer::new().remote();
    let listing = remote.listing(root).await.unwrap();
    for tree in [fs::listing(&locked).unwrap(), listing] {
        assert!(tree.access.unwrap().read_only());
        let entry = tree.entries.iter().find(|e| e.name == "开放").unwrap();
        assert_eq!(entry.access, Some(DirAccess::WRITABLE));
    }
    assert!(remote.listing(dir.0.to_str().unwrap()).await.unwrap().entries.iter()
        .any(|e| e.name == "限定" && e.access.unwrap().read_only()));
    assert_eq!(remote.listing(open).await.unwrap().access, Some(DirAccess::WRITABLE), "empty directory");

    // 绕过界面直接请求修改也必须拒绝。样品本身可删，仍不能在只读父目录内删除。
    denied(fs::mkdir(&locked, "本机").unwrap_err());
    denied(remote.mkdir(root, "远端").await.unwrap_err());
    denied(remote.rename(root, "样品.txt", "改名").await.unwrap_err());
    denied(remote.remove(root, names(&["样品.txt"])).await.unwrap().reason.unwrap());
    denied(remote.remove(dir.0.to_str().unwrap(), names(&["限定"])).await.unwrap().reason.unwrap());
    denied(fs::make_dirs(&locked, &names(&["new/sub"])).unwrap_err());

    assert_eq!(remote.copy(root, names(&["样品.txt"]), out).await.unwrap().done, 1);
    assert_eq!(std::fs::read(dest.join("样品.txt")).unwrap(), b"fixture");
    denied(remote.copy(out, names(&["样品.txt"]), root).await.unwrap().reason.unwrap());
    assert_eq!(fs::copy(&locked, &names(&["样品.txt"]), &child, &AtomicI32::new(0)).unwrap().done, 1);
    remote.rename(open, "样品.txt", "改名").await.unwrap();
    assert_eq!(remote.remove(open, names(&["改名"])).await.unwrap().done, 1);
    remote.mkdir(open, "子文件夹").await.unwrap();

    // 发到只读目录、本机下载到只读目录、覆盖已有文件、续传都走同一权限边界。
    let path = file.to_str().unwrap();
    remote.begin("get", TaskRoot::Read { path: path.into() }).await.unwrap();
    remote.download("get", path, &target(&dest, "收到"), &|_| {}).await.unwrap();
    assert_eq!(std::fs::read(dest.join("收到")).unwrap(), b"fixture");
    denied(remote.download("get", path, &target(&locked, "收到"), &|_| {}).await.unwrap_err());
    remote.begin("put", TaskRoot::Write { dir: root.into(), name: "样品.txt".into() }).await.unwrap();
    denied(remote.upload("put", &dest.join("收到"), target(&locked, "样品.txt"), &|_| {}).await.unwrap_err());
    assert_eq!(std::fs::read(&file).unwrap(), b"fixture");
    assert!(!locked.join(".ggyc-temp.part").exists());
    assert_eq!(visible(&locked), ["开放", "样品.txt"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn file_and_subdirectory_permissions_and_individual_failures_are_distinct() {
    let dir = Dir::new();
    let (home, folders) = (dir.sub("可创建"), dir.sub("只能建目录"));
    let file = home.join("不可删除");
    std::fs::write(&file, b"keep").unwrap();
    // FRFX + FILE_ADD_FILE + FILE_ADD_SUBDIRECTORY，不允许删除子项。
    let _parent = TestAcl::set(&home, "0x1200af");
    let _child = TestAcl::set(&file, "FRFX");
    let _folders = TestAcl::set(&folders, "0x1200ad");
    let remote = Peer::new().remote();
    let root = home.to_str().unwrap();
    assert_eq!(remote.listing(root).await.unwrap().access, Some(DirAccess::WRITABLE));
    let sub = folders.to_str().unwrap();
    assert_eq!(remote.listing(sub).await.unwrap().access, Some(DirAccess { files: false, folders: true }));
    remote.mkdir(sub, "可以").await.unwrap();
    denied(remote.copy(root, names(&["不可删除"]), sub).await.unwrap().reason.unwrap());
    denied(remote.rename(root, "不可删除", "不应成功").await.unwrap_err());
    denied(remote.remove(root, names(&["不可删除"])).await.unwrap().reason.unwrap());
    assert_eq!(std::fs::read(file).unwrap(), b"keep");
}

#[test]
fn revoking_access_before_publish_prevents_overwrite_and_privileged_cleanup() {
    let dir = Dir::new();
    let home = dir.sub("目标");
    std::fs::write(home.join("原件"), b"keep").unwrap();
    let offer = FileInfo { size: 0, mtime: 0, exec: false };
    let mut request = target(&home, "原件");
    let cancel = AtomicBool::new(false);
    let fs::Ready::Receive(part) = fs::prepare(&request, offer, &cancel).unwrap() else { panic!() };
    let path = part.path().to_owned();
    let _home = TestAcl::set(&home, "FRFX");
    denied(part.publish(offer, Policy::Overwrite).unwrap_err());
    // 旧的临时文件本身可删，所属目录变成只读后也不能再删。
    denied(fs::discard(&home, &[("原件".into(), "temp".into())]).unwrap_err());
    let _part = TestAcl::set(&path, "FRFX");
    request.resumed = true;
    denied(fs::prepare(&request, offer, &cancel).err().unwrap());
    denied(fs::discard(&home, &[("原件".into(), "temp".into())]).unwrap_err());
    assert!(path.is_file());
    assert_eq!(std::fs::read(home.join("原件")).unwrap(), b"keep");
}

#[tokio::test(flavor = "multi_thread")]
async fn recursive_delete_checks_nested_read_only_folders_before_removing_any_items() {
    let dir = Dir::new();
    let tree = dir.sub("可写");
    let locked = dir.sub("可写/子目录/只读");
    let sibling = tree.join("同级");
    let file = locked.join("保留");
    std::fs::write(&sibling, b"sibling").unwrap();
    std::fs::write(&file, b"keep").unwrap();
    let remote = Peer::new().remote();
    {
        let _acl = TestAcl::set(&locked, "FRFX");
        let result = remote.remove(dir.0.to_str().unwrap(), names(&["可写"])).await.unwrap();
        denied(result.reason.unwrap());
        assert_eq!(std::fs::read(&sibling).unwrap(), b"sibling");
        assert_eq!(std::fs::read(&file).unwrap(), b"keep");
    }
    assert_eq!(fs::remove(&dir.0, &names(&["可写"])).done, 1);
    assert!(!tree.exists());
}
