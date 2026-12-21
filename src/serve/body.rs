//! hyper 响应体：小 JSON 用 `Full<Bytes>`，文件 / NDJSON 用有界通道流式发送。

use std::convert::Infallible;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::pin::Pin;
use std::task::{Context, Poll};

use http_body_util::Full;
use hyper::body::{Body, Bytes, Frame};
use tokio::sync::mpsc;

const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const STREAM_BUFFER_FRAMES: usize = 4;

/// 统一响应体：错误类型固定为 `Infallible`（流中断直接结束，由 Content-Length 约束客户端察觉）。
pub enum ServeBody {
    Full(Full<Bytes>),
    Channel(ChannelBody),
    Empty,
}

impl ServeBody {
    pub fn empty() -> Self {
        Self::Empty
    }

    pub fn full(bytes: impl Into<Bytes>) -> Self {
        Self::Full(Full::new(bytes.into()))
    }

    pub fn channel(rx: mpsc::Receiver<Bytes>) -> Self {
        Self::Channel(ChannelBody { rx })
    }
}

impl Body for ServeBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.get_mut() {
            ServeBody::Full(full) => Body::poll_frame(Pin::new(full), cx),
            ServeBody::Channel(channel) => Body::poll_frame(Pin::new(channel), cx),
            ServeBody::Empty => Poll::Ready(None),
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            ServeBody::Full(full) => full.is_end_stream(),
            ServeBody::Channel(_) => false,
            ServeBody::Empty => true,
        }
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        match self {
            ServeBody::Full(full) => full.size_hint(),
            ServeBody::Channel(_) => hyper::body::SizeHint::default(),
            ServeBody::Empty => hyper::body::SizeHint::with_exact(0),
        }
    }
}

pub struct ChannelBody {
    rx: mpsc::Receiver<Bytes>,
}

impl Body for ChannelBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(bytes)) => Poll::Ready(Some(Ok(Frame::data(bytes)))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// 创建一个空的有界字节通道，供异步任务写入 NDJSON 等流式 body。
pub fn byte_channel() -> (mpsc::Sender<Bytes>, ServeBody) {
    let (tx, rx) = mpsc::channel(STREAM_BUFFER_FRAMES);
    (tx, ServeBody::channel(rx))
}

/// 从 `file` 的 `offset` 开始流式发送至多 `len` 字节（`None` 表示到文件尾）。
/// 用阻塞线程读文件、异步有界通道背压；接收端断开后读线程退出。
pub fn file_stream(file: File, offset: u64, len: Option<u64>) -> ServeBody {
    let (tx, rx) = mpsc::channel(STREAM_BUFFER_FRAMES);
    tokio::task::spawn_blocking(move || {
        let mut file = file;
        if offset > 0 && file.seek(SeekFrom::Start(offset)).is_err() {
            return;
        }
        let mut remaining = len;
        let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
        loop {
            let max_read = match remaining {
                Some(0) => break,
                Some(rem) => rem.min(buf.len() as u64) as usize,
                None => buf.len(),
            };
            let read = match file.read(&mut buf[..max_read]) {
                Ok(0) => break,
                Ok(read) => read,
                Err(_) => break,
            };
            if let Some(rem) = remaining.as_mut() {
                *rem = rem.saturating_sub(read as u64);
            }
            if tx
                .blocking_send(Bytes::copy_from_slice(&buf[..read]))
                .is_err()
            {
                break;
            }
        }
    });
    ServeBody::channel(rx)
}
