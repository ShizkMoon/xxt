//! `HttpTransport::fetch_binary` 的 2 MiB 上限流式执行测试：用本机回环 HTTP/1.1
//! 服务验证 Content-Length 预拒绝、流式超限立即中止与半文件清理，不触外网。

use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use xxt::proto::transport::{BinaryRequest, HttpTransport, Transport};

static NEXT_CASE: AtomicU32 = AtomicU32::new(0);

fn temp_path(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "xxt-transport-binary-{}-{}-{tag}.bin",
        process::id(),
        NEXT_CASE.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_file(&path);
    path
}

async fn read_http_request(stream: &mut TcpStream) {
    let mut total = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let read = stream.read(&mut buf).await.unwrap();
        if read == 0 {
            break;
        }
        total.extend_from_slice(&buf[..read]);
        if total.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
}

fn request(path: &Path, max_bytes: Option<u64>, url: String) -> BinaryRequest {
    BinaryRequest {
        url,
        referer: None,
        cookies: Vec::new(),
        path: path.to_path_buf(),
        max_bytes,
    }
}

#[tokio::test]
async fn fetch_binary_rejects_oversized_content_length_before_creating_file() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_http_request(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10000\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        stream.flush().await.unwrap();
    });

    let path = temp_path("content-length");
    let transport = HttpTransport::new().unwrap();
    let err = transport
        .fetch_binary(request(&path, Some(1024), format!("http://{addr}/big.png")))
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("Content-Length 10000"),
        "错误应指明 Content-Length 超限：{err}"
    );
    assert!(!path.exists(), "超限拒绝前不得创建落盘文件");
    server.await.unwrap();
}

#[tokio::test]
async fn fetch_binary_streaming_limit_aborts_early_and_removes_partial_file() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_http_request(&mut stream).await;
        let first = vec![b'a'; 1024];
        let second = vec![b'b'; 100];
        let mut head =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
        head.extend_from_slice(format!("{:x}\r\n", first.len()).as_bytes());
        head.extend_from_slice(&first);
        head.extend_from_slice(b"\r\n");
        head.extend_from_slice(format!("{:x}\r\n", second.len()).as_bytes());
        head.extend_from_slice(&second);
        head.extend_from_slice(b"\r\n");
        stream.write_all(&head).await.unwrap();
        stream.flush().await.unwrap();
        // 若客户端把整段正文缓冲完才检查上限，就会卡在这里直到超时。
        tokio::time::sleep(Duration::from_secs(5)).await;
        let _ = stream.write_all(b"0\r\n\r\n").await;
        let _ = stream.flush().await;
    });

    let path = temp_path("streaming");
    let transport = HttpTransport::new().unwrap();
    let outcome = tokio::time::timeout(
        Duration::from_secs(3),
        transport.fetch_binary(request(
            &path,
            Some(1024),
            format!("http://{addr}/stream.png"),
        )),
    )
    .await
    .expect("流式读取应在第二块超限时立即中止，而不是等响应结束");
    let err = outcome.expect_err("超过 max_bytes 必须报错");
    let message = err.to_string();
    assert!(
        message.contains("超过大小上限 1024 字节") && message.contains("已写 1024 字节"),
        "错误应说明上限与已写字节：{message}"
    );
    assert!(!path.exists(), "中止后必须删除半截下载文件");
    server.abort();
}
