//! 跨进程文件锁：桌面与 Windows 服务共用一份配置后，vault/settings 的读-改-写
//! 必须跨进程串行化，否则后写覆盖先写丢更新。锁文件为目标文件旁的 `<name>.lock`，
//! 用操作系统文件锁（Windows LockFileEx / Unix flock），进程退出自动释放。
//!
//! @author kongweiguang

use std::{
    fs::{File, OpenOptions},
    path::Path,
};

use crate::error::InfraError;

/// 跨进程排他锁守卫，析构时释放操作系统文件锁。
pub(crate) struct CrossProcessLock {
    _file: File,
}

/// 对目标文件旁的 `.lock` 侧车文件加跨进程排他锁（阻塞等待）。
pub(crate) fn lock_sibling(target: &Path) -> Result<CrossProcessLock, InfraError> {
    let mut lock_name = target
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_default();
    lock_name.push(".lock");
    let lock_path = target.with_file_name(lock_name);
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| InfraError::storage_io("创建配置目录", err))?;
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|err| InfraError::storage_io("打开跨进程锁文件", err))?;
    file.lock()
        .map_err(|err| InfraError::storage_io("获取跨进程文件锁", err))?;
    Ok(CrossProcessLock { _file: file })
}
