//! 被控端接受连接，Windows 文件进程以登录用户可用的管理员权限读取、普通权限修改。
//! 主控端的连接和任务队列在 `file-session` 库里，协议和队列本身在 `file-transfer` 库里。

#[cfg(any(target_os = "windows", target_os = "macos"))]
pub(crate) mod host;
#[cfg(any(target_os = "windows", target_os = "macos"))]
pub(crate) use file_session as link;
#[cfg(target_os = "windows")]
pub(crate) mod worker;
