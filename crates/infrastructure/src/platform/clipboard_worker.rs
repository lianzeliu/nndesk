//! 剪贴板专用长生命周期单线程工作者：唯一驱动实例常驻同一线程，读写与隐私探测串行执行。
//!
//! 治本要点：Linux X11/Wayland 的 selection owner 必须由同一长生命周期实例持有，
//! Windows 剪贴板句柄须在已附着活动输入桌面的同一线程上访问；因此所有命令经通道投递到单一后台线程。
//!
//! @author kongweiguang

use std::{
    path::PathBuf,
    sync::{Mutex, mpsc},
    thread::{self, JoinHandle},
};

use nndesk_application::ports::system::ClipboardPayload;

use crate::{
    error::InfraError,
    platform::clipboard_files::{ClipboardBackend, SingleThreadClipboardDriver},
};

enum WorkerCommand {
    Read {
        reply: mpsc::Sender<Result<Option<ClipboardPayload>, InfraError>>,
    },
    Write {
        payload: ClipboardPayload,
        reply: mpsc::Sender<Result<(), InfraError>>,
    },
    ProbePrivacy {
        reply: mpsc::Sender<Result<bool, InfraError>>,
    },
    ReadFiles {
        reply: mpsc::Sender<Result<Vec<PathBuf>, InfraError>>,
    },
    WriteFiles {
        paths: Vec<PathBuf>,
        reply: mpsc::Sender<Result<(), InfraError>>,
    },
    Shutdown,
}

struct WorkerHandle {
    tx: Option<mpsc::Sender<WorkerCommand>>,
    thread: Option<JoinHandle<()>>,
}

impl WorkerHandle {
    /// 发送关闭指令并等待后台线程退出，保证驱动在其所属线程内析构。
    fn shutdown(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(WorkerCommand::Shutdown);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

type DriverFactory<D> = Box<dyn FnMut() -> Result<D, InfraError> + Send + 'static>;
type WorkerStarter = Box<dyn FnOnce() -> Result<WorkerHandle, InfraError> + Send>;

/// 通用长生命周期单线程剪贴板后端。
pub struct PersistentClipboardWorkerBackend {
    state: Mutex<WorkerSlot>,
}

enum WorkerSlot {
    Uninitialized(Option<WorkerStarter>),
    Running(WorkerHandle),
    Stopped,
}

impl PersistentClipboardWorkerBackend {
    /// 使用自定义单线程驱动工厂构造惰性持久后台工作后端（首次读写才启动线程与驱动）。
    pub fn from_factory<D, F>(factory: F) -> Self
    where
        D: SingleThreadClipboardDriver + 'static,
        F: FnMut() -> Result<D, InfraError> + Send + 'static,
    {
        let starter: WorkerStarter = Box::new(move || {
            let boxed_factory: DriverFactory<D> = Box::new(factory);
            spawn_clipboard_worker_thread(boxed_factory)
        });
        Self {
            state: Mutex::new(WorkerSlot::Uninitialized(Some(starter))),
        }
    }

    /// 在专用线程上探测隐私豁免标记；线程不可用时按「已标记」保守处理，宁可漏同步也不外泄。
    pub fn probe_privacy_marked(&self) -> bool {
        self.dispatch(|reply| WorkerCommand::ProbePrivacy { reply })
            .unwrap_or(true)
    }

    /// 惰性启动后台线程并同步等待一条命令的结果。
    fn dispatch<T>(
        &self,
        build_command: impl FnOnce(mpsc::Sender<Result<T, InfraError>>) -> WorkerCommand,
    ) -> Result<T, InfraError> {
        let tx = {
            let mut slot = self.state.lock().map_err(|_| InfraError::Clipboard {
                reason: "剪贴板后台线程状态锁已中毒".to_owned(),
            })?;
            match &mut *slot {
                WorkerSlot::Uninitialized(starter_opt) => {
                    let starter = starter_opt.take().ok_or_else(|| InfraError::Clipboard {
                        reason: "剪贴板后台线程初始化工厂已失效".to_owned(),
                    })?;
                    let handle = starter()?;
                    let sender = handle.tx.clone().ok_or_else(|| InfraError::Clipboard {
                        reason: "剪贴板后台线程通道未就绪".to_owned(),
                    })?;
                    *slot = WorkerSlot::Running(handle);
                    sender
                }
                WorkerSlot::Running(handle) => {
                    handle.tx.clone().ok_or_else(|| InfraError::Clipboard {
                        reason: "剪贴板后台线程已关闭".to_owned(),
                    })?
                }
                WorkerSlot::Stopped => {
                    return Err(InfraError::Clipboard {
                        reason: "剪贴板后台线程已停止，拒绝新请求".to_owned(),
                    });
                }
            }
        };

        let (reply_tx, reply_rx) = mpsc::channel();
        tx.send(build_command(reply_tx))
            .map_err(|_| InfraError::Clipboard {
                reason: "剪贴板后台工作线程已意外退出".to_owned(),
            })?;
        reply_rx.recv().map_err(|_| InfraError::Clipboard {
            reason: "等待剪贴板后台工作线程响应失败".to_owned(),
        })?
    }
}

impl ClipboardBackend for PersistentClipboardWorkerBackend {
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError> {
        self.dispatch(|reply| WorkerCommand::Read { reply })
    }

    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        let cloned = payload.clone();
        self.dispatch(|reply| WorkerCommand::Write {
            payload: cloned,
            reply,
        })
    }

    fn is_privacy_marked(&self) -> bool {
        self.probe_privacy_marked()
    }

    fn read_files_raw(&self) -> Result<Vec<PathBuf>, InfraError> {
        self.dispatch(|reply| WorkerCommand::ReadFiles { reply })
    }

    fn write_files_raw(&self, paths: &[PathBuf]) -> Result<(), InfraError> {
        let cloned = paths.to_vec();
        self.dispatch(|reply| WorkerCommand::WriteFiles {
            paths: cloned,
            reply,
        })
    }
}

impl Drop for PersistentClipboardWorkerBackend {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.state.lock()
            && let WorkerSlot::Running(mut handle) =
                std::mem::replace(&mut *slot, WorkerSlot::Stopped)
        {
            handle.shutdown();
        }
    }
}

/// 启动命名后台线程：驱动在线程内惰性创建、复用并最终析构。
fn spawn_clipboard_worker_thread<D>(
    mut factory: DriverFactory<D>,
) -> Result<WorkerHandle, InfraError>
where
    D: SingleThreadClipboardDriver + 'static,
{
    let (tx, rx) = mpsc::channel::<WorkerCommand>();
    let thread = thread::Builder::new()
        .name("nndesk-clipboard-worker".to_owned())
        .spawn(move || {
            let mut driver: Option<D> = None;
            while let Ok(command) = rx.recv() {
                match command {
                    WorkerCommand::Read { reply } => {
                        let result =
                            ensure_driver(&mut driver, &mut factory).and_then(|d| d.read());
                        let _ = reply.send(result);
                    }
                    WorkerCommand::Write { payload, reply } => {
                        let result = ensure_driver(&mut driver, &mut factory)
                            .and_then(|d| d.write(&payload));
                        let _ = reply.send(result);
                    }
                    WorkerCommand::ProbePrivacy { reply } => {
                        let result =
                            ensure_driver(&mut driver, &mut factory).map(|d| d.is_privacy_marked());
                        let _ = reply.send(result);
                    }
                    WorkerCommand::ReadFiles { reply } => {
                        let result =
                            ensure_driver(&mut driver, &mut factory).and_then(|d| d.read_files());
                        let _ = reply.send(result);
                    }
                    WorkerCommand::WriteFiles { paths, reply } => {
                        let result = ensure_driver(&mut driver, &mut factory)
                            .and_then(|d| d.write_files(&paths));
                        let _ = reply.send(result);
                    }
                    WorkerCommand::Shutdown => break,
                }
            }
            drop(driver);
        })
        .map_err(|err| InfraError::Clipboard {
            reason: format!("启动专用剪贴板后台线程失败：{err}"),
        })?;
    Ok(WorkerHandle {
        tx: Some(tx),
        thread: Some(thread),
    })
}

/// 确保线程内驱动实例存在（失败时下次命令重试创建）。
fn ensure_driver<'a, D>(
    slot: &'a mut Option<D>,
    factory: &mut DriverFactory<D>,
) -> Result<&'a mut D, InfraError> {
    if slot.is_none() {
        *slot = Some(factory()?);
    }
    slot.as_mut().ok_or_else(|| InfraError::Clipboard {
        reason: "剪贴板驱动实例不可用".to_owned(),
    })
}
