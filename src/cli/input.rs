//! CLI 输入侧：`--input` JSON 读取、密码读取、profile 解析。

use std::io::{BufRead, IsTerminal as _, Read, Write};
use std::path::Path;

use serde_json::Value;

use crate::kernel::error::{ErrorCode, KernelError};
use crate::kernel::store::{Profile, Store};

/// 非 TTY 密码首行的读取上限（字节）：只读首行，管道未关闭也立即返回。
const MAX_PASSWORD_BYTES: u64 = 1024;
/// TTY 密码提示（写 stderr；密码本身不回显）。
const PASSWORD_PROMPT: &str = "密码: ";

/// 读取 `--input <file|->` 的 JSON；文件不存在/不可读与 JSON 语法错误都返回 `KernelError`。
pub fn read_json_input(spec: &str) -> Result<Value, KernelError> {
    let text = if spec == "-" {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text).map_err(|err| {
            KernelError::new(ErrorCode::InputMissing, format!("读取 stdin 失败：{err}"))
        })?;
        text
    } else {
        std::fs::read_to_string(spec).map_err(|err| {
            KernelError::new(
                ErrorCode::InputMissing,
                format!("读取输入文件失败：{spec}: {err}"),
            )
        })?
    };
    serde_json::from_str(&text).map_err(|err| {
        KernelError::new(
            ErrorCode::ValidationFailed,
            format!("输入文件不是合法 JSON：{spec}: {err}"),
        )
    })
}

/// 从 stdin 读取密码：TTY 隐藏回显；非 TTY 只读首行。密码不进 argv 与错误。
pub fn read_password() -> Result<String, KernelError> {
    let password = if std::io::stdin().is_terminal() {
        read_password_tty()?
    } else {
        read_password_pipe()?
    };
    if password.is_empty() {
        return Err(KernelError::invalid_args("密码不能为空"));
    }
    Ok(password)
}

/// 推断密码读取时用于关闭/恢复回显的守卫。
#[cfg_attr(not(any(unix, windows, test)), allow(dead_code))]
trait EchoGuard {
    fn disable(&mut self) -> Result<(), KernelError>;
    fn restore(&mut self);
}

/// 密码输入核心流程：先写提示到 stderr，关闭回显，只读一行，随后恢复回显。
#[cfg_attr(not(any(unix, test)), allow(dead_code))]
fn read_password_tty_with<R: BufRead, W: Write, G: EchoGuard>(
    reader: &mut R,
    err: &mut W,
    guard: &mut G,
) -> Result<String, KernelError> {
    write!(err, "{PASSWORD_PROMPT}")
        .map_err(|err| KernelError::internal(format!("写密码提示失败：{err}")))?;
    err.flush()
        .map_err(|err| KernelError::internal(format!("写密码提示失败：{err}")))?;
    if let Err(error) = guard.disable() {
        guard.restore();
        return Err(error);
    }
    let mut line = String::new();
    let read = reader.read_line(&mut line);
    guard.restore();
    let _ = writeln!(err);
    read.map_err(|err| {
        KernelError::new(ErrorCode::InputMissing, format!("读取 stdin 失败：{err}"))
    })?;
    Ok(strip_line_ending(line))
}

fn strip_line_ending(mut text: String) -> String {
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    } else if text.ends_with('\r') {
        text.pop();
    }
    text
}

fn read_password_pipe() -> Result<String, KernelError> {
    let stdin = std::io::stdin();
    let mut reader = stdin.lock();
    read_password_from_pipe(&mut reader)
}

fn read_password_from_pipe<R: BufRead>(reader: &mut R) -> Result<String, KernelError> {
    let mut limited = reader.take(MAX_PASSWORD_BYTES);
    let mut bytes = Vec::new();
    limited.read_until(b'\n', &mut bytes).map_err(|err| {
        KernelError::new(ErrorCode::InputMissing, format!("读取 stdin 失败：{err}"))
    })?;
    if bytes.len() as u64 >= MAX_PASSWORD_BYTES && !bytes.ends_with(b"\n") {
        return Err(KernelError::invalid_args(format!(
            "密码行超过 {MAX_PASSWORD_BYTES} 字节上限"
        )));
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| KernelError::new(ErrorCode::InputMissing, "密码不是合法 UTF-8"))?;
    Ok(strip_line_ending(text))
}

#[cfg(unix)]
mod unix_termios {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};

    const STDIN_FD: i32 = 0;
    const TCSANOW: i32 = 0;
    const SIGHUP: i32 = 1;
    const SIGINT: i32 = 2;
    const SIGTERM: i32 = 15;
    const SIGNALS: [i32; 3] = [SIGHUP, SIGINT, SIGTERM];

    #[repr(C, align(16))]
    #[derive(Clone, Copy)]
    pub struct TermiosState([u8; 256]);

    impl TermiosState {
        pub const fn zeroed() -> Self {
            Self([0; 256])
        }
    }

    extern "C" {
        fn tcgetattr(fd: i32, termios: *mut c_void) -> i32;
        fn tcsetattr(fd: i32, optional_actions: i32, termios: *const c_void) -> i32;
        fn signal(signum: i32, handler: usize) -> usize;
        fn raise(signum: i32) -> i32;
    }

    static mut SAVED_TERMIOS: TermiosState = TermiosState::zeroed();
    static mut PREV_HANDLERS: [usize; 3] = [0; 3];
    static ACTIVE: AtomicBool = AtomicBool::new(false);

    extern "C" fn restore_and_reraise(signum: i32) {
        unsafe {
            if ACTIVE.swap(false, Ordering::SeqCst) {
                let saved = std::ptr::addr_of!(SAVED_TERMIOS).cast::<c_void>();
                tcsetattr(STDIN_FD, TCSANOW, saved);
            }
            for (index, &sig) in SIGNALS.iter().enumerate() {
                if sig == signum {
                    signal(sig, PREV_HANDLERS[index]);
                }
            }
            raise(signum);
        }
    }

    pub fn save() -> Option<TermiosState> {
        let mut state = TermiosState::zeroed();
        let state_ptr = std::ptr::addr_of_mut!(state).cast::<c_void>();
        (unsafe { tcgetattr(STDIN_FD, state_ptr) } == 0).then_some(state)
    }

    pub fn restore(state: &TermiosState) {
        let state_ptr = std::ptr::addr_of!(state).cast::<c_void>();
        unsafe {
            tcsetattr(STDIN_FD, TCSANOW, state_ptr);
        }
    }

    pub struct SignalGuard {
        installed: bool,
    }

    impl SignalGuard {
        pub fn install(state: &TermiosState) -> Self {
            unsafe {
                SAVED_TERMIOS = *state;
                for (index, &sig) in SIGNALS.iter().enumerate() {
                    PREV_HANDLERS[index] = signal(sig, restore_and_reraise as usize);
                }
            }
            ACTIVE.store(true, Ordering::SeqCst);
            Self { installed: true }
        }
    }

    impl Drop for SignalGuard {
        fn drop(&mut self) {
            if self.installed {
                unsafe {
                    for (index, &sig) in SIGNALS.iter().enumerate() {
                        signal(sig, PREV_HANDLERS[index]);
                    }
                }
                ACTIVE.store(false, Ordering::SeqCst);
            }
        }
    }
}

#[cfg(unix)]
struct UnixEchoGuard {
    saved_stty: String,
    termios: unix_termios::TermiosState,
    signal_guard: Option<unix_termios::SignalGuard>,
    restored: bool,
}

#[cfg(unix)]
impl UnixEchoGuard {
    fn new() -> Result<Self, KernelError> {
        let output = std::process::Command::new("stty")
            .arg("-g")
            .output()
            .map_err(|err| KernelError::internal(format!("读取终端状态失败：{err}")))?;
        if !output.status.success() {
            return Err(KernelError::internal("读取终端状态失败：stty -g 返回非零"));
        }
        let saved_stty = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if saved_stty.is_empty() {
            return Err(KernelError::internal("读取终端状态失败：stty -g 输出为空"));
        }
        let termios = unix_termios::save()
            .ok_or_else(|| KernelError::internal("读取终端 termios 状态失败"))?;
        let signal_guard = unix_termios::SignalGuard::install(&termios);
        Ok(Self {
            saved_stty,
            termios,
            signal_guard: Some(signal_guard),
            restored: false,
        })
    }
}

#[cfg(unix)]
impl EchoGuard for UnixEchoGuard {
    fn disable(&mut self) -> Result<(), KernelError> {
        match std::process::Command::new("stty").arg("-echo").status() {
            Ok(status) if status.success() => Ok(()),
            Ok(_) => {
                self.restore();
                Err(KernelError::internal(
                    "关闭终端回显失败：stty -echo 返回非零",
                ))
            }
            Err(err) => {
                self.restore();
                Err(KernelError::internal(format!("关闭终端回显失败：{err}")))
            }
        }
    }

    fn restore(&mut self) {
        if self.restored {
            return;
        }
        self.restored = true;
        let restored = std::process::Command::new("stty")
            .arg(&self.saved_stty)
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if !restored {
            unix_termios::restore(&self.termios);
        }
        self.signal_guard.take();
    }
}

#[cfg(unix)]
impl Drop for UnixEchoGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

#[cfg(unix)]
fn read_password_tty() -> Result<String, KernelError> {
    let mut guard = UnixEchoGuard::new()?;
    let stdin = std::io::stdin();
    let mut reader = stdin.lock();
    let stderr = std::io::stderr();
    let mut err = stderr.lock();
    read_password_tty_with(&mut reader, &mut err, &mut guard)
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetStdHandle(n_std_handle: u32) -> *mut std::ffi::c_void;
    fn GetConsoleMode(h_console_handle: *mut std::ffi::c_void, lp_mode: *mut u32) -> i32;
    fn SetConsoleMode(h_console_handle: *mut std::ffi::c_void, dw_mode: u32) -> i32;
    fn ReadConsoleW(
        h_console_input: *mut std::ffi::c_void,
        lp_buffer: *mut std::ffi::c_void,
        n_number_of_chars_to_read: u32,
        lp_number_of_chars_read: *mut u32,
        lp_reserved: *mut std::ffi::c_void,
    ) -> i32;
}

#[cfg(windows)]
struct WindowsEchoGuard {
    handle: *mut std::ffi::c_void,
    mode: u32,
    restored: bool,
}

#[cfg(windows)]
impl WindowsEchoGuard {
    const STD_INPUT_HANDLE: u32 = (-10i32) as u32;
    const ENABLE_PROCESSED_INPUT: u32 = 0x0001;
    const ENABLE_ECHO_INPUT: u32 = 0x0004;

    fn new() -> Result<Self, KernelError> {
        let handle = unsafe { GetStdHandle(Self::STD_INPUT_HANDLE) };
        let mut mode = 0u32;
        if unsafe { GetConsoleMode(handle, &mut mode) } == 0 {
            return Err(KernelError::internal("读取终端模式失败"));
        }
        Ok(Self {
            handle,
            mode,
            restored: false,
        })
    }
}

#[cfg(windows)]
impl EchoGuard for WindowsEchoGuard {
    fn disable(&mut self) -> Result<(), KernelError> {
        let new_mode = self.mode & !(Self::ENABLE_ECHO_INPUT | Self::ENABLE_PROCESSED_INPUT);
        if unsafe { SetConsoleMode(self.handle, new_mode) } == 0 {
            return Err(KernelError::internal("关闭终端回显失败"));
        }
        Ok(())
    }

    fn restore(&mut self) {
        if self.restored {
            return;
        }
        self.restored = true;
        unsafe {
            SetConsoleMode(self.handle, self.mode);
        }
    }
}

#[cfg(windows)]
impl Drop for WindowsEchoGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

#[cfg(windows)]
fn read_password_tty() -> Result<String, KernelError> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStringExt;

    let mut guard = WindowsEchoGuard::new()?;
    {
        let stderr = std::io::stderr();
        let mut err = stderr.lock();
        write!(err, "{PASSWORD_PROMPT}")
            .map_err(|err| KernelError::internal(format!("写密码提示失败：{err}")))?;
        err.flush()
            .map_err(|err| KernelError::internal(format!("写密码提示失败：{err}")))?;
    }
    if let Err(error) = guard.disable() {
        guard.restore();
        return Err(error);
    }
    let mut buffer = [0u16; 1024];
    let mut read = 0u32;
    let ok = unsafe {
        ReadConsoleW(
            guard.handle,
            buffer.as_mut_ptr().cast::<c_void>(),
            buffer.len() as u32,
            &mut read,
            std::ptr::null_mut(),
        )
    };
    guard.restore();
    let _ = writeln!(std::io::stderr());
    if ok == 0 {
        return Err(KernelError::internal("读取控制台密码失败"));
    }
    let os = std::ffi::OsString::from_wide(&buffer[..read as usize]);
    let text = os.to_string_lossy().to_string();
    if text.contains('\u{3}') {
        return Err(KernelError::new(ErrorCode::Interrupted, "已取消密码输入"));
    }
    Ok(strip_line_ending(text))
}

#[cfg(not(any(unix, windows)))]
fn read_password_tty() -> Result<String, KernelError> {
    let stderr = std::io::stderr();
    let mut err = stderr.lock();
    write!(err, "{PASSWORD_PROMPT}")
        .map_err(|err| KernelError::internal(format!("写密码提示失败：{err}")))?;
    err.flush()
        .map_err(|err| KernelError::internal(format!("写密码提示失败：{err}")))?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).map_err(|err| {
        KernelError::new(ErrorCode::InputMissing, format!("读取 stdin 失败：{err}"))
    })?;
    Ok(strip_line_ending(line))
}

/// 解析 `--profile`：数字 id 必须存在；否则按 name/phone 唯一匹配。
pub fn resolve_profile_id(store: &Store, raw: &str) -> Result<i64, KernelError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(KernelError::invalid_args("--profile 不能为空"));
    }
    if let Ok(id) = raw.parse::<i64>() {
        if id > 0 && store.profile(id).map_err(KernelError::from)?.is_some() {
            return Ok(id);
        }
    }
    let profiles = store.list_profiles().map_err(KernelError::from)?;
    let matches: Vec<&Profile> = profiles
        .iter()
        .filter(|profile| profile.name == raw || profile.phone == raw)
        .collect();
    match matches.len() {
        0 => Err(KernelError::new(
            ErrorCode::NotFound,
            "找不到匹配的 profile",
        )),
        1 => Ok(matches[0].id),
        _ => Err(KernelError::new(
            ErrorCode::AmbiguousTarget,
            "profile 名称或手机号匹配到多个账号，请改用数字 id",
        )),
    }
}

/// 解析并取出完整 profile。
pub fn resolve_profile(store: &Store, raw: &str) -> Result<Profile, KernelError> {
    let id = resolve_profile_id(store, raw)?;
    store
        .profile(id)
        .map_err(KernelError::from)?
        .ok_or_else(|| KernelError::new(ErrorCode::NotFound, format!("找不到 profile：{id}")))
}

/// 读取 key 文件或环境变量；只返回去空白后的明文，不打印。
pub fn load_api_key(key_file: Option<&Path>) -> Result<String, KernelError> {
    if let Some(path) = key_file {
        let text = std::fs::read_to_string(path).map_err(|err| {
            KernelError::new(
                ErrorCode::InputMissing,
                format!("读取 key 文件失败：{}: {err}", path.display()),
            )
        })?;
        let key = text.trim().to_string();
        if key.is_empty() {
            return Err(KernelError::invalid_args("key 文件为空"));
        }
        return Ok(key);
    }
    let key = std::env::var("XXT_API_KEY")
        .unwrap_or_default()
        .trim()
        .to_string();
    if key.is_empty() {
        return Err(KernelError::invalid_args(
            "远程模式需要 --key-file 或 XXT_API_KEY",
        ));
    }
    Ok(key)
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, Cursor, Read};

    use super::*;

    struct FakeEcho {
        events: Vec<&'static str>,
        fail: bool,
    }

    impl EchoGuard for FakeEcho {
        fn disable(&mut self) -> Result<(), KernelError> {
            self.events.push("disable");
            if self.fail {
                Err(KernelError::internal("关闭回显失败"))
            } else {
                Ok(())
            }
        }

        fn restore(&mut self) {
            self.events.push("restore");
        }
    }

    #[test]
    fn tty_path_prompts_hides_then_restores_echo_and_strips_line_end() {
        let mut reader = Cursor::new(b"secret-pass\r\n".to_vec());
        let mut err = Vec::new();
        let mut echo = FakeEcho {
            events: Vec::new(),
            fail: false,
        };
        let password = read_password_tty_with(&mut reader, &mut err, &mut echo).expect("读取密码");
        assert_eq!(password, "secret-pass");
        assert_eq!(String::from_utf8(err).expect("stderr"), "密码: \n");
        assert_eq!(echo.events, ["disable", "restore"]);
    }

    #[test]
    fn tty_path_restores_echo_when_disable_fails() {
        let mut reader = Cursor::new(b"secret-pass\n".to_vec());
        let mut err = Vec::new();
        let mut echo = FakeEcho {
            events: Vec::new(),
            fail: true,
        };
        let error = read_password_tty_with(&mut reader, &mut err, &mut echo).expect_err("应失败");
        assert!(error.message().contains("关闭回显失败"));
        assert_eq!(echo.events, ["disable", "restore"]);
    }

    #[test]
    fn pipe_mode_stops_at_first_line_without_waiting_for_eof() {
        struct OpenPipe {
            data: &'static [u8],
            pos: usize,
        }
        impl Read for OpenPipe {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let available = &self.data[self.pos..];
                if available.is_empty() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "写端尚未关闭",
                    ));
                }
                let count = available.len().min(buf.len());
                buf[..count].copy_from_slice(&available[..count]);
                self.pos += count;
                Ok(count)
            }
        }
        impl BufRead for OpenPipe {
            fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
                let available = &self.data[self.pos..];
                if available.is_empty() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "写端尚未关闭",
                    ));
                }
                Ok(available)
            }

            fn consume(&mut self, amount: usize) {
                self.pos += amount;
            }
        }

        let mut pipe = OpenPipe {
            data: b"first-line\r\nsecond-line\n",
            pos: 0,
        };
        let password = read_password_from_pipe(&mut pipe).expect("只读首行");
        assert_eq!(password, "first-line");
        assert_eq!(&pipe.data[pipe.pos..], b"second-line\n");
    }

    #[test]
    fn pipe_mode_rejects_empty_or_oversize_line_as_configured() {
        let mut reader = Cursor::new(b"\nrest\n".to_vec());
        assert_eq!(read_password_from_pipe(&mut reader).expect("空行"), "");

        let mut oversize = vec![b'a'; MAX_PASSWORD_BYTES as usize + 1];
        oversize.push(b'\n');
        let mut reader = Cursor::new(oversize);
        let error = read_password_from_pipe(&mut reader).expect_err("超长行应拒绝");
        assert!(error.message().contains("上限"));
    }
}
