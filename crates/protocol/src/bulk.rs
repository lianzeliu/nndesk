//! Plane 3 低优先级批量流协议：文件分块续传与 BLAKE3 校验、端口映射隧道。
//! `RemoteTerminal` 子通道与帧仅保留 wire 兼容（旧版对端），本端不再提供远程终端功能，收到即回不支持。
//!
//! @author kongweiguang

use nndesk_domain::{PortProtocol, TransferId};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::ProtocolError;

/// Plane 3 单条批量流帧上限（8 MiB），覆盖最大 4 MiB 文件分块与 `1MB` 终端回放块。
pub const MAX_BULK_FRAME_BYTES: usize = 8 * 1024 * 1024;
/// 双向虚拟文件按需拉流的默认滑动请求窗口大小（8 MiB），防止慢速消费端阻塞流或无界读取占满发送缓冲。
pub const DEFAULT_VIRTUAL_STREAM_WINDOW_BYTES: u64 = 8 * 1024 * 1024;
const LENGTH_PREFIX_BYTES: usize = 4;

/// Plane 3 独立 Bi-Stream 的业务子通道标识，写入流首字节以便接收端路由分发。
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum BulkChannelKind {
    FileTransfer = 1,
    PortForward = 2,
    RemoteTerminal = 3,
    FileBrowser = 4,
}

impl BulkChannelKind {
    /// 从单字节首部解析批量流类型，拒绝未知子通道。
    pub fn from_byte(byte: u8) -> Result<Self, ProtocolError> {
        match byte {
            1 => Ok(Self::FileTransfer),
            2 => Ok(Self::PortForward),
            3 => Ok(Self::RemoteTerminal),
            4 => Ok(Self::FileBrowser),
            other => Err(ProtocolError::InvalidTag {
                kind: "bulk_channel",
                tag: other,
            }),
        }
    }
}

/// 远端文件浏览器条目类型，区分盘符/根目录、文件夹与普通文件。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum RemoteFsEntryKind {
    Drive,
    Directory,
    File,
}

/// 远端文件浏览器单条目录项元数据。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RemoteFsEntry {
    pub name: String,
    pub path: String,
    pub kind: RemoteFsEntryKind,
    pub size_bytes: u64,
    pub modified_unix_secs: i64,
}

/// 远端文件浏览器请求/响应帧：列盘符与快捷目录、列目录内容、新建文件夹。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum FileBrowserFrame {
    ListRoots,
    ListDir {
        path: String,
    },
    CreateDir {
        parent_path: String,
        name: String,
    },
    DirListing {
        path: String,
        parent: Option<String>,
        entries: Vec<RemoteFsEntry>,
        error: Option<String>,
    },
    OpResult {
        ok: bool,
        path: String,
        error: Option<String>,
    },
}

/// 文件传输分块、断点续传与 BLAKE3 完整性校验帧。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum FileTransferFrame {
    Offer {
        transfer_id: TransferId,
        file_name: String,
        remote_path: String,
        total_bytes: u64,
        chunk_size: u32,
        blake3_hash: [u8; 32],
    },
    Accept {
        transfer_id: TransferId,
        resume_offset: u64,
    },
    Reject {
        transfer_id: TransferId,
        reason: String,
    },
    Chunk {
        transfer_id: TransferId,
        offset: u64,
        data: Vec<u8>,
    },
    Ack {
        transfer_id: TransferId,
        next_offset: u64,
    },
    Complete {
        transfer_id: TransferId,
        blake3_hash: [u8; 32],
    },
    Cancel {
        transfer_id: TransferId,
        reason: String,
    },
    DownloadRequest {
        transfer_id: TransferId,
        remote_path: String,
        resume_offset: u64,
    },
    /// 窗口化按需流范围请求（`FEAT_BIDIR_VIRTUAL_FILE_TREE` 协商后启用，单次默认请求 `8 MiB` 窗口）：
    /// 发送端从 `offset` 起最多发送 `max_bytes` 字节后即发出本窗口 `Complete`，配合接收端滑动续窗与即时 `Cancel`。
    StreamRangeRequest {
        transfer_id: TransferId,
        remote_path: String,
        offset: u64,
        max_bytes: u64,
    },
    /// 带被控端真实落盘路径的上传确认（`FEAT_TRANSFER_RESOLVED_PATH` 协商后启用）：
    /// 末尾追加保持既有 `postcard` 变体序号不变，将 `/@drop/...` 或 `/incoming/` 解析后的实际绝对路径回传给主控端。
    AcceptWithPath {
        transfer_id: TransferId,
        resume_offset: u64,
        resolved_path: String,
    },
}

/// 端口映射隧道多路复用帧。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum PortForwardFrame {
    Open {
        stream_id: u64,
        rule_id: Uuid,
        protocol: PortProtocol,
        target_host: String,
        target_port: u16,
    },
    OpenAck {
        stream_id: u64,
        accepted: bool,
        reason: Option<String>,
    },
    Data {
        stream_id: u64,
        payload: Vec<u8>,
    },
    Close {
        stream_id: u64,
        reason: Option<String>,
    },
}

/// 旧版远程终端会话上限（仅 wire 校验保留，功能已删除）。
pub const MAX_PERSISTENT_TERMINAL_SESSIONS: usize = 5;
const MIN_TERMINAL_COLS: u16 = 2;
const MIN_TERMINAL_ROWS: u16 = 1;
const MAX_TERMINAL_COLS: u16 = 1_000;
const MAX_TERMINAL_ROWS: u16 = 500;

/// 旧版命名持久化远程终端会话摘要（仅 wire 兼容保留，功能已删除）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalSessionInfo {
    pub session_id: String,
    pub name: String,
    pub shell: String,
    pub rows: u16,
    pub cols: u16,
    pub created_at_unix_secs: i64,
    pub alive: bool,
}

impl TerminalSessionInfo {
    fn validate(&self) -> Result<(), ProtocolError> {
        if self.session_id.trim().is_empty() || self.name.trim().is_empty() {
            return Err(ProtocolError::InvalidPayload {
                reason: "终端会话标识与名称均不能为空".to_owned(),
            });
        }
        validate_terminal_dimensions(self.rows, self.cols)
    }
}

fn validate_terminal_dimensions(rows: u16, cols: u16) -> Result<(), ProtocolError> {
    if !(MIN_TERMINAL_ROWS..=MAX_TERMINAL_ROWS).contains(&rows)
        || !(MIN_TERMINAL_COLS..=MAX_TERMINAL_COLS).contains(&cols)
    {
        return Err(ProtocolError::InvalidPayload {
            reason: format!(
                "终端行列数超出合法区间 rows {MIN_TERMINAL_ROWS}..={MAX_TERMINAL_ROWS} cols {MIN_TERMINAL_COLS}..={MAX_TERMINAL_COLS}"
            ),
        });
    }
    Ok(())
}

/// v3 命名持久化远端终端交互帧（支持最多 5 个命名持久 PTY 会话、历史回放与热附着）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum RemoteTerminalFrame {
    /// 查询被控端当前全部命名持久化终端会话。
    ListSessions,
    /// 返回被控端当前持久化终端会话列表及最大配额（默认 5 个）。
    SessionsListed {
        sessions: Vec<TerminalSessionInfo>,
        max_sessions: u8,
    },
    /// 新建命名持久化终端会话（`shell` 为空时由被控端自动探测 `pwsh` -> `powershell` -> `cmd` / 登录 Shell）。
    Open {
        session_id: String,
        name: String,
        shell: Option<String>,
        rows: u16,
        cols: u16,
    },
    /// 重连附着既有持久化终端会话，触发 `1MB` 环形历史回放与两阶段重绘。
    Attach {
        session_id: String,
        rows: u16,
        cols: u16,
    },
    /// 重命名指定持久化终端会话标签。
    Rename {
        session_id: String,
        new_name: String,
    },
    /// 销毁并终止指定持久化终端会话。
    Kill { session_id: String },
    /// 向指定终端会话写入标准输入字节流。
    Stdin { session_id: String, data: Vec<u8> },
    /// 终端输出字节块（`is_replay = true` 表示附着时的历史环形缓冲回放数据）。
    Stdout {
        session_id: String,
        is_replay: bool,
        data: Vec<u8>,
    },
    /// 调整指定终端会话视口行列数。
    Resize {
        session_id: String,
        rows: u16,
        cols: u16,
    },
    /// 终端子进程退出或操作失败回执。
    Exit {
        session_id: String,
        exit_code: i32,
        reason: Option<String>,
    },
}

impl RemoteTerminalFrame {
    /// 校验终端帧中的会话数上限、非空标识与合法行列尺寸边界。
    pub fn validate(&self) -> Result<(), ProtocolError> {
        match self {
            Self::SessionsListed { sessions, .. } => {
                if sessions.len() > MAX_PERSISTENT_TERMINAL_SESSIONS {
                    return Err(ProtocolError::InvalidPayload {
                        reason: format!(
                            "持久化终端会话列表超出上限 {}：实际 {}",
                            MAX_PERSISTENT_TERMINAL_SESSIONS,
                            sessions.len()
                        ),
                    });
                }
                for item in sessions {
                    item.validate()?;
                }
            }
            Self::Open {
                session_id,
                name,
                rows,
                cols,
                ..
            } => {
                if session_id.trim().is_empty() || name.trim().is_empty() {
                    return Err(ProtocolError::InvalidPayload {
                        reason: "终端 Open 会话 ID 与名称均不能为空".to_owned(),
                    });
                }
                validate_terminal_dimensions(*rows, *cols)?;
            }
            Self::Attach {
                session_id,
                rows,
                cols,
            }
            | Self::Resize {
                session_id,
                rows,
                cols,
            } => {
                if session_id.trim().is_empty() {
                    return Err(ProtocolError::InvalidPayload {
                        reason: "终端会话 ID 不能为空".to_owned(),
                    });
                }
                validate_terminal_dimensions(*rows, *cols)?;
            }
            Self::Rename {
                session_id,
                new_name,
            } if session_id.trim().is_empty() || new_name.trim().is_empty() => {
                return Err(ProtocolError::InvalidPayload {
                    reason: "终端 Rename 会话 ID 与新名称均不能为空".to_owned(),
                });
            }
            _ => {}
        }
        Ok(())
    }
}

/// Plane 3 统一批量流消息封包。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum BulkFrame {
    FileTransfer(FileTransferFrame),
    PortForward(PortForwardFrame),
    RemoteTerminal(RemoteTerminalFrame),
    FileBrowser(FileBrowserFrame),
}

/// 计算任意字节片段的 BLAKE3 32 字节摘要，供文件传输 Offer 与接收端校验共用。
pub fn compute_blake3(data: &[u8]) -> [u8; 32] {
    *blake3::hash(data).as_bytes()
}

/// 将 `BulkFrame` 编码为 4 字节大端长度前缀 + `postcard` 负载。
pub fn encode_bulk_frame(frame: &BulkFrame) -> Result<Vec<u8>, ProtocolError> {
    if let BulkFrame::RemoteTerminal(term) = frame {
        term.validate()?;
    }
    let payload =
        postcard::to_allocvec(frame).map_err(|err| ProtocolError::Codec(err.to_string()))?;
    if payload.len() > MAX_BULK_FRAME_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            max: MAX_BULK_FRAME_BYTES,
            actual: payload.len(),
        });
    }
    let mut framed = Vec::with_capacity(LENGTH_PREFIX_BYTES + payload.len());
    framed.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    framed.extend_from_slice(&payload);
    Ok(framed)
}

/// 从完整单帧字节切片解码 `BulkFrame`。
pub fn decode_bulk_frame(bytes: &[u8]) -> Result<BulkFrame, ProtocolError> {
    match try_decode_bulk_frame(bytes)? {
        Some((frame, consumed)) if consumed == bytes.len() => Ok(frame),
        Some((_, consumed)) => Err(ProtocolError::InvalidPayload {
            reason: format!(
                "批量流帧存在多余尾随字节：已消费 {consumed}，总长 {}",
                bytes.len()
            ),
        }),
        None => Err(ProtocolError::BufferTooShort {
            expected: if bytes.len() < LENGTH_PREFIX_BYTES {
                LENGTH_PREFIX_BYTES
            } else {
                LENGTH_PREFIX_BYTES.saturating_add(u32::from_be_bytes(
                    bytes[0..4].try_into().expect("4 bytes"),
                ) as usize)
            },
            actual: bytes.len(),
        }),
    }
}

/// 流式尝试解码单条 `BulkFrame`，半包返回 `Ok(None)`，超限长度立刻拒绝。
pub fn try_decode_bulk_frame(bytes: &[u8]) -> Result<Option<(BulkFrame, usize)>, ProtocolError> {
    if bytes.len() < LENGTH_PREFIX_BYTES {
        return Ok(None);
    }
    let payload_len = u32::from_be_bytes(bytes[0..4].try_into().expect("4 bytes")) as usize;
    if payload_len > MAX_BULK_FRAME_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            max: MAX_BULK_FRAME_BYTES,
            actual: payload_len,
        });
    }
    let total = LENGTH_PREFIX_BYTES + payload_len;
    if bytes.len() < total {
        return Ok(None);
    }
    let frame: BulkFrame = postcard::from_bytes(&bytes[LENGTH_PREFIX_BYTES..total])
        .map_err(|err| ProtocolError::Codec(err.to_string()))?;
    if let BulkFrame::RemoteTerminal(term) = &frame {
        term.validate()?;
    }
    Ok(Some((frame, total)))
}
