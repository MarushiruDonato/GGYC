//! 线上格式：4 字节大端长度加 JSON 的控制消息；文件内容也分块，见 [`crate::pack`]。
//!
//! 每条流的第一个字节说明用途（[`STREAM_OP`] / [`STREAM_LINK`]），之后主控端发一条 [`Request`]。
//! 对方的每条答复都是 `Result<T, Failure>`，失败原因可以直接显示给用户。

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// 协议版本。两端不一致时由主控端提示更新。
pub const VERSION: u32 = 3;

/// 这条流是一个文件操作，内容由登录用户身份的进程处理。
pub const STREAM_OP: u8 = 1;
/// 这条流传连接本身的控制消息 [`LinkSignal`]，由持有网络连接的一方处理。
pub const STREAM_LINK: u8 = 2;

const MAX_FRAME: usize = 64 * 1024;
/// 一块文件内容的大小。
pub const CHUNK: usize = 256 * 1024;
/// 一条列表消息最多装这么多字节的条目，给 JSON 外壳留出余量。
const BATCH_BYTES: usize = 40 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Code {
    /// 对方锁屏了。只有旧版被控端会这样答复
    Locked,
    /// 对方还没有人登录
    NoUser,
    NotFound,
    Denied,
    DiskFull,
    /// 目标位置已经有同名文件，见 [`Failure::existing`]
    Exists,
    /// 源文件在传输过程中变了
    SourceChanged,
    /// 收完后校验不一致
    Corrupt,
    /// 名字或路径不合法
    Invalid,
    /// 文件正被别的程序占用
    Busy,
    /// 连接断了。只在本机产生，不会出现在线上
    Link,
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Failure {
    pub code: Code,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub existing: Option<FileInfo>,
}

impl Failure {
    pub fn new(code: Code, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), existing: None }
    }

    pub fn invalid(name: &str) -> Self {
        Self::new(Code::Invalid, format!("名字或路径无效：{name}"))
    }

    pub fn link(err: impl std::fmt::Display) -> Self {
        Self::new(Code::Link, format!("连接中断：{err}"))
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Failure {}

pub type Reply<T> = Result<T, Failure>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileInfo {
    pub size: u64,
    /// 修改时间，Unix 毫秒
    pub mtime: i64,
    /// 能直接运行（Unix 的可执行权限）。Windows 和旧版本不带
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exec: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// 列目录时是名字；展开文件夹时是用 `/` 分隔的相对路径
    pub name: String,
    #[serde(default)]
    pub dir: bool,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub mtime: i64,
    /// 不在列表里显示：受保护的系统文件。旧版本把普通隐藏项也标在这里
    #[serde(default)]
    pub hidden: bool,
    /// 普通隐藏项，照常显示，只是颜色淡一些
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dimmed: bool,
    /// 只在浏览目录时附在子文件夹上。文件和展开传输任务时省略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<DirAccess>,
}

/// 普通用户在目录里的创建权限。两种权限可以不同（例如系统盘根目录）。
/// 只供界面决定操作是否可用，实际修改时仍由文件系统检查。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirAccess {
    pub files: bool,
    pub folders: bool,
}

impl DirAccess {
    pub const WRITABLE: Self = Self { files: true, folders: true };

    pub fn read_only(self) -> bool {
        !self.files && !self.folders
    }

    pub fn accepts(self, folder: bool) -> bool {
        if folder { self.folders } else { self.files }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Place {
    pub label: String,
    pub path: String,
    /// 本地固定盘根目录的权限，用于“此电脑”里的粘贴。旧版和未探测的盘符省略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<DirAccess>,
}

/// 对方是谁、有哪些常用位置。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Places {
    pub version: u32,
    /// 登录用户的标识，只用来判断续传时是不是换了人
    pub user: String,
    /// 打开窗口时先看的目录
    pub home: String,
    pub places: Vec<Place>,
}

/// 目标位置已有同名文件时怎么办。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Policy {
    /// 报 [`Code::Exists`]，由用户决定
    #[default]
    Ask,
    KeepBoth,
    Overwrite,
}

/// 任务能碰的范围。登记以后不能超出。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TaskRoot {
    /// 从对方取走这个文件或文件夹
    Read { path: String },
    /// 往对方的 `dir` 里写入名为 `name` 的文件或文件夹
    Write { dir: String, name: String },
}

/// 收文件的一方要的信息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Target {
    /// 目标目录的绝对路径
    pub dir: String,
    /// 目录内的相对路径，用 `/` 分隔
    pub rel: String,
    /// 未完成部分的标识：同一任务的同一文件每次都一样，靠它找到上次的部分
    pub part: String,
    #[serde(default)]
    pub policy: Policy,
    /// 上次可能已经传完、只是没收到答复：没有未完成部分、目标位置又有大小和修改时间都相同的文件时，
    /// 和发送方核对内容，一致就当作传完了
    #[serde(default)]
    pub resumed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// 答复 `Places`
    Hello { version: u32 },
    /// 答复一串 `Batch`
    List { path: String },
    /// 答复新目录的路径
    Mkdir { parent: String, name: String },
    /// 给 `dir` 里的 `name` 改名，答复 `()`
    Rename { dir: String, name: String, to: String },
    /// 永久删除 `dir` 里的这些文件和文件夹，答复 [`Outcome`]
    Remove { dir: String, names: Vec<String> },
    /// 把 `dir` 里的这些文件和文件夹复制到 `to`，答复 [`Outcome`]
    Copy { dir: String, names: Vec<String>, to: String },
    /// 登记任务，答复登录用户的标识
    Begin { task: String, root: TaskRoot },
    /// 展开任务里的文件夹，答复一串 `Batch`；单个文件时只有一项，相对路径为空
    Walk { task: String, path: String },
    /// 建好任务需要的目录，答复 `()`
    MakeDirs { task: String, dir: String, rels: Vec<String> },
    /// 之后对方按 [`crate::body::send`] 的角色发文件
    Get { task: String, path: String },
    /// 之后对方按 [`crate::body::recv`] 的角色收文件
    Put { task: String, target: Target },
    /// 删掉取消的任务留下的未完成部分，答复 `()`
    Discard { task: String, dir: String, parts: Vec<(String, String)> },
}

/// 一批文件操作的结果。某一项失败不影响其余的。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Outcome {
    /// 完成的项数
    pub done: usize,
    /// 没有完成、或者只完成了一部分的项数
    pub failed: usize,
    /// 第一个失败的原因
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<Failure>,
}

impl Outcome {
    pub(crate) fn add(&mut self, result: Reply<()>) {
        match result {
            Ok(()) => self.done += 1,
            Err(failure) => {
                self.failed += 1;
                self.reason.get_or_insert(failure);
            }
        }
    }

    pub(crate) fn merge(&mut self, other: Self) {
        self.done += other.done;
        self.failed += other.failed;
        self.reason = self.reason.take().or(other.reason);
    }
}

/// 列表分批发送，`last` 为真时结束。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Batch {
    pub entries: Vec<Entry>,
    pub last: bool,
    /// 展开文件夹时读不了的子目录（相对路径）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unreadable: Vec<String>,
    /// 列目录的最后一批携带当前目录的权限，空目录也有。旧版不发这个字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<DirAccess>,
}

/// 连接级的控制消息。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkSignal {
    /// 主控端正在看某台电脑的画面，发送方要让出带宽
    pub yielding: bool,
}

/// 发送方对一个文件的描述。
pub type Offer = FileInfo;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Answer {
    /// 已有的字节数
    pub offset: u64,
    /// 已有部分的 BLAKE3
    pub hash: String,
    /// 旧版本只凭大小和时间认定上次已经传完，这是保存的名字
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done: Option<String>,
    /// 核对的是目标位置的完整文件，不是未完成部分。对不上只说明那是别的文件，不算续传失败
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub whole: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Start {
    pub offset: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trailer {
    /// 整个文件的 BLAKE3
    pub hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saved {
    /// 实际保存的相对路径（同名时可能加了序号）
    pub rel: String,
}

pub async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(tx: &mut W, msg: &T) -> Reply<()> {
    let body = serde_json::to_vec(msg).map_err(|e| Failure::new(Code::Other, e.to_string()))?;
    if body.len() > MAX_FRAME {
        return Err(Failure::new(Code::Other, "控制消息过大"));
    }
    write_block(tx, &body).await.map_err(Failure::link)
}

pub async fn read_frame<R: AsyncRead + Unpin, T: DeserializeOwned>(rx: &mut R) -> Reply<T> {
    let mut body = Vec::new();
    read_block(rx, &mut body, MAX_FRAME).await.map_err(Failure::link)?;
    serde_json::from_slice(&body).map_err(|e| Failure::new(Code::Other, format!("对方发来的消息无法识别：{e}")))
}

/// 读对方的答复，把它报告的失败展开成 `Err`。
pub async fn read_reply<R: AsyncRead + Unpin, T: DeserializeOwned>(rx: &mut R) -> Reply<T> {
    read_frame::<_, Reply<T>>(rx).await?
}

pub(crate) async fn write_block<W: AsyncWrite + Unpin>(tx: &mut W, body: &[u8]) -> std::io::Result<()> {
    write_parts(tx, body.len() as u32, body).await
}

pub(crate) async fn write_parts<W: AsyncWrite + Unpin>(tx: &mut W, len: u32, body: &[u8]) -> std::io::Result<()> {
    tx.write_all(&len.to_be_bytes()).await?;
    tx.write_all(body).await?;
    tx.flush().await
}

/// 读一条消息，返回长度。`max` 之外的长度当作协议错误，不会按对方说的大小分配内存。
pub(crate) async fn read_block<R: AsyncRead + Unpin>(rx: &mut R, buf: &mut Vec<u8>, max: usize) -> std::io::Result<usize> {
    let mut len = [0u8; 4];
    rx.read_exact(&mut len).await?;
    let len = u32::from_be_bytes(len) as usize;
    if len > max {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "消息过大"));
    }
    buf.resize(len, 0);
    rx.read_exact(buf).await?;
    Ok(len)
}

/// 把一串字符串按消息大小分批。
pub fn chunk_strings(items: Vec<String>) -> Vec<Vec<String>> {
    batches(items, |s| s.len() * 2 + 8)
}

pub(crate) fn batches<T>(items: Vec<T>, cost: impl Fn(&T) -> usize) -> Vec<Vec<T>> {
    let (mut out, mut cur, mut used) = (Vec::new(), Vec::new(), 0);
    for item in items {
        let c = cost(&item);
        if used + c > BATCH_BYTES && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
            used = 0;
        }
        used += c;
        cur.push(item);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

pub(crate) fn entry_cost(e: &Entry) -> usize {
    e.name.len() * 2 + if e.access.is_some() { 150 } else { 100 }
}
