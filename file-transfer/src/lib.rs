//! 两台已配对电脑之间的文件浏览和传输。
//!
//! 所有操作都由主控端发起，每个操作用一条独立的双向流（见 [`proto`]）。本库只认字节流，不管
//! 网络连接和配对。被控端把流转给登录用户的文件进程，服务代理不接触路径。
//! Windows 两侧的 [`fs`] 均以进程可用的权限读取，只以普通用户权限修改。
//!
//! - [`fs`]：列目录、展开文件夹、同名处理、落盘，以及复制、改名、删除。两端共用，也负责检查对方给的名字。
//! - [`body`]：一个文件的收发，含断点续传和整文件校验。上传和下载用同一份代码，只是角色互换。
//! - [`queue`]：主控端的任务队列，暂停、继续、同名询问、进度。

pub mod body;
pub mod fs;
mod pack;
pub mod proto;
pub mod queue;
pub mod remote;
pub mod server;

pub use proto::{Code, DirAccess, Entry, Failure, Outcome, Places};
pub use queue::{Direction, Queue, TaskState};
pub use remote::Remote;
pub use server::FileServer;
