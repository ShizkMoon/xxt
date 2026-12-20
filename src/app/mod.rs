//! 用例层：CLI 与 TUI 共用（D2）。命令只管参数与输出格式，流程都在这里。

pub mod account;
pub mod answers;
pub mod probe;
pub mod read;

#[cfg(debug_assertions)]
pub mod replay;

pub mod temp;

use std::path::{Path, PathBuf};

use crate::proto::error::ProtoError;
use crate::proto::transport::{HttpTransport, Request, Response, Transport};
use anyhow::Result;

use crate::config::Paths;
use crate::creds::MasterKey;

/// 一次命令运行的上下文：配置目录、主密钥、可选的回放目录。
pub struct App {
    pub paths: Paths,
    pub master: MasterKey,
    pub replay: Option<PathBuf>,
}

impl App {
    pub fn open(paths: Paths, replay: Option<PathBuf>) -> Result<Self> {
        let master = MasterKey::load_or_create(&paths)?;
        Ok(Self {
            paths,
            master,
            replay,
        })
    }
}

/// 网络出口的静态二选一：真网或 `--replay`（仅 debug 构建）。
/// 用枚举而不是 `dyn Transport`，因为只有两个实现，装箱没有收益（`Transport` 的注释同理由）。
pub enum TransportChoice {
    Live(HttpTransport),
    #[cfg(debug_assertions)]
    Replay(replay::ReplayTransport),
}

impl Transport for TransportChoice {
    async fn send(&self, request: Request) -> Result<Response, ProtoError> {
        match self {
            Self::Live(transport) => transport.send(request).await,
            #[cfg(debug_assertions)]
            Self::Replay(transport) => transport.send(request).await,
        }
    }
}

pub fn open_transport(replay: Option<&Path>) -> Result<TransportChoice> {
    #[cfg(debug_assertions)]
    if let Some(dir) = replay {
        return Ok(TransportChoice::Replay(replay::ReplayTransport::new(dir)));
    }
    // release 构建没有 replay 变体，参数只能是 None（clap 也不会接受 --replay）。
    let _ = replay;
    Ok(TransportChoice::Live(
        HttpTransport::new().map_err(anyhow::Error::from)?,
    ))
}
