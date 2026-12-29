//! 数据目录单实例锁 `serve.lock`：进程持有期间独占，进程崩溃后由 OS 自动释放。
//!
//! Unix 用 `flock(LOCK_EX|LOCK_NB)`；Windows 用 `share_mode(0)`（不共享读写）打开，
//! 持有句柄期间其他进程打开失败，句柄随进程结束关闭。文件保留在数据目录，不删除，
//! 避免删除与另一个等待打开者之间的竞态。

#![allow(unsafe_code)] // 平台 FFI 边界，已收敛在本文件最小范围。

#[cfg(unix)]
mod imp {
    use std::fs::{File, OpenOptions};
    use std::io::Write as _;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::path::Path;

    use crate::kernel::error::{ErrorCode, KernelError};

    unsafe extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }

    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    const LOCK_UN: i32 = 8;

    pub(crate) struct ServeLock {
        file: File,
    }

    impl ServeLock {
        pub(crate) fn acquire(path: &Path) -> Result<Self, KernelError> {
            let mut file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(path)
                .map_err(|err| KernelError::internal(format!("打开 serve.lock 失败：{err}")))?;
            let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || matches!(err.raw_os_error(), Some(11) | Some(35))
                {
                    return Err(KernelError::new(
                        ErrorCode::Conflict,
                        "数据目录已有另一个 xxt serve 在运行",
                    )
                    .with_details(serde_json::json!({
                        "lock_file": path.display().to_string()
                    })));
                }
                return Err(KernelError::internal(format!(
                    "锁定 serve.lock 失败：{err}"
                )));
            }
            let _ = file.set_len(0);
            let _ = writeln!(file, "{}", std::process::id());
            let _ = file.flush();
            Ok(Self { file })
        }
    }

    impl Drop for ServeLock {
        fn drop(&mut self) {
            unsafe {
                flock(self.file.as_raw_fd(), LOCK_UN);
            }
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::fs::{File, OpenOptions};
    use std::io::Write as _;
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::path::Path;

    use crate::kernel::error::{ErrorCode, KernelError};

    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_LOCK_VIOLATION: i32 = 33;

    pub(crate) struct ServeLock {
        #[allow(dead_code)]
        file: File,
    }

    impl ServeLock {
        pub(crate) fn acquire(path: &Path) -> Result<Self, KernelError> {
            let mut file = match OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .share_mode(0)
                .open(path)
            {
                Ok(file) => file,
                Err(err)
                    if matches!(
                        err.raw_os_error(),
                        Some(ERROR_SHARING_VIOLATION) | Some(ERROR_LOCK_VIOLATION)
                    ) =>
                {
                    return Err(KernelError::new(
                        ErrorCode::Conflict,
                        "数据目录已有另一个 xxt serve 在运行",
                    )
                    .with_details(serde_json::json!({
                        "lock_file": path.display().to_string()
                    })));
                }
                Err(err) => {
                    return Err(KernelError::internal(format!(
                        "打开 serve.lock 失败：{err}"
                    )));
                }
            };
            let _ = file.set_len(0);
            let _ = writeln!(file, "{}", std::process::id());
            let _ = file.flush();
            Ok(Self { file })
        }
    }

    // 句柄关闭（drop）即释放 Windows 共享模式锁。
}

#[cfg(not(any(unix, windows)))]
mod imp {
    use std::fs::{File, OpenOptions};
    use std::io::Write as _;
    use std::path::Path;

    use crate::kernel::error::{ErrorCode, KernelError};

    pub(crate) struct ServeLock {
        file: File,
    }

    impl ServeLock {
        pub(crate) fn acquire(path: &Path) -> Result<Self, KernelError> {
            let mut file = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(path)
                .map_err(|err| {
                    if err.kind() == std::io::ErrorKind::AlreadyExists {
                        KernelError::new(ErrorCode::Conflict, "数据目录已有 xxt serve 在运行")
                    } else {
                        KernelError::internal(format!("创建 serve.lock 失败：{err}"))
                    }
                })?;
            let _ = writeln!(file, "{}", std::process::id());
            Ok(Self { file })
        }
    }
}

pub(crate) use imp::ServeLock;
