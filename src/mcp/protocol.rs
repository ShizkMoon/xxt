//! MCP stdio 协议循环：JSON-RPC 编解码、分派与响应。

use std::collections::VecDeque;
use std::io::{self, Write as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::task::JoinSet;

use super::{INSTRUCTIONS, LATEST_PROTOCOL_VERSION, SUPPORTED_PROTOCOL_VERSIONS, Server};
use crate::kernel::error::KernelError;

const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
const MAX_INFLIGHT_TOOL_CALLS: usize = 16;
const MAX_PENDING_TOOL_CALLS: usize = 256;
const EOF_GRACE: Duration = Duration::from_millis(200);
const BUSY_MESSAGE: &str = "服务繁忙：待处理的 tools/call 已达上限";

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32602;
const INVALID_PARAMS: i64 = -32602;
const METHOD_NOT_FOUND: i64 = -32601;
const INTERNAL_ERROR: i64 = -32603;

type SharedWriter = Arc<Mutex<std::io::Stdout>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum LineKind {
    Control,
    ToolSingle,
    ToolBatch,
}

struct QueuedLine {
    kind: LineKind,
    bytes: Vec<u8>,
}

#[derive(Clone)]
struct ServeShared {
    server: Arc<Server>,
    writer: SharedWriter,
    failed: Arc<AtomicBool>,
    shutdown_tx: watch::Sender<bool>,
    tool_semaphore: Arc<Semaphore>,
    job_semaphore: Arc<Semaphore>,
    done_tx: mpsc::UnboundedSender<()>,
}

impl ServeShared {
    fn spawn_line(&self, tasks: &mut JoinSet<()>, bytes: Vec<u8>) {
        let shared = self.clone();
        tasks.spawn(async move {
            let response = handle_line(&shared.server, &bytes, &shared.tool_semaphore).await;
            shared.write_response(response).await;
        });
    }

    fn spawn_tool_job(
        &self,
        tasks: &mut JoinSet<()>,
        job_permit: OwnedSemaphorePermit,
        queued: QueuedLine,
    ) {
        let shared = self.clone();
        tasks.spawn(async move {
            let _job_permit = job_permit;
            let tool_permit = match queued.kind {
                LineKind::ToolSingle => Some(
                    Arc::clone(&shared.tool_semaphore)
                        .acquire_owned()
                        .await
                        .expect("MCP 工具信号量不应关闭"),
                ),
                _ => None,
            };
            let response = handle_line(&shared.server, &queued.bytes, &shared.tool_semaphore).await;
            shared.write_response(response).await;
            drop(tool_permit);
            drop(_job_permit);
            let _ = shared.done_tx.send(());
        });
    }

    fn spawn_response(&self, tasks: &mut JoinSet<()>, response: Option<Value>) {
        let shared = self.clone();
        tasks.spawn(async move { shared.write_response(response).await });
    }

    async fn write_response(&self, response: Option<Value>) {
        write_outcome(&self.writer, &self.failed, &self.shutdown_tx, response).await;
    }

    fn dispatch_pending(&self, pending: &mut VecDeque<QueuedLine>, tasks: &mut JoinSet<()>) {
        while let Some(queued) = pending.pop_front() {
            let Ok(job_permit) = Arc::clone(&self.job_semaphore).try_acquire_owned() else {
                pending.push_front(queued);
                break;
            };
            self.spawn_tool_job(tasks, job_permit, queued);
        }
    }
}

pub(crate) async fn serve(server: Arc<Server>) -> Result<(), KernelError> {
    let writer: SharedWriter = Arc::new(Mutex::new(std::io::stdout()));
    let failed = Arc::new(AtomicBool::new(false));
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let (line_tx, mut line_rx) = mpsc::unbounded_channel::<io::Result<LineEvent>>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut reader = LineReader::new(stdin.lock());
        loop {
            let event = reader.next_line();
            let stop = !matches!(event, Ok(LineEvent::Line(_) | LineEvent::TooLong));
            if line_tx.send(event).is_err() || stop {
                break;
            }
        }
    });
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<()>();
    let shared = ServeShared {
        server,
        writer,
        failed,
        shutdown_tx,
        tool_semaphore: Arc::new(Semaphore::new(MAX_INFLIGHT_TOOL_CALLS)),
        job_semaphore: Arc::new(Semaphore::new(MAX_INFLIGHT_TOOL_CALLS)),
        done_tx,
    };
    let mut pending: VecDeque<QueuedLine> = VecDeque::new();
    let mut tasks: JoinSet<()> = JoinSet::new();
    let mut input_closed = false;

    while !input_closed {
        while let Some(joined) = tasks.try_join_next() {
            if let Err(err) = joined {
                eprintln!("xxt mcp 调用任务异常：{err}");
            }
        }
        if *shutdown_rx.borrow() {
            break;
        }
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            received = done_rx.recv() => {
                if received.is_some() {
                    shared.dispatch_pending(&mut pending, &mut tasks);
                }
            }
            event = line_rx.recv() => {
                match event {
                    None => {
                        input_closed = true;
                    }
                    Some(Ok(LineEvent::Eof)) => {
                        input_closed = true;
                    }
                    Some(Ok(LineEvent::TooLong)) => {
                        shared.spawn_response(
                            &mut tasks,
                            Some(rpc_error(
                                Value::Null,
                                PARSE_ERROR,
                                "Parse error: 输入行超过大小上限",
                            )),
                        );
                    }
                    Some(Ok(LineEvent::Line(bytes))) => {
                        if bytes.iter().all(|byte| byte.is_ascii_whitespace()) {
                            continue;
                        }
                        match classify_line(&bytes) {
                            LineKind::Control => shared.spawn_line(&mut tasks, bytes),
                            kind => {
                                if pending.len() >= MAX_PENDING_TOOL_CALLS {
                                    shared.spawn_response(
                                        &mut tasks,
                                        busy_response(&bytes),
                                    );
                                } else {
                                    pending.push_back(QueuedLine { kind, bytes });
                                    shared.dispatch_pending(&mut pending, &mut tasks);
                                }
                            }
                        }
                    }
                    Some(Err(err)) => {
                        eprintln!("xxt mcp 读取 stdin 失败：{err}");
                        return Err(KernelError::internal("读取 MCP stdin 失败"));
                    }
                }
            }
        }
    }

    if *shutdown_rx.borrow() {
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        return Err(KernelError::internal("写 MCP stdout 失败"));
    }

    pending.clear();
    let grace = tokio::time::sleep(EOF_GRACE);
    tokio::pin!(grace);
    loop {
        if tasks.is_empty() {
            break;
        }
        tokio::select! {
            joined = tasks.join_next() => match joined {
                Some(Ok(())) => {}
                Some(Err(err)) => eprintln!("xxt mcp 调用任务异常：{err}"),
                None => break,
            },
            _ = &mut grace => {
                tasks.abort_all();
                break;
            }
        }
    }
    while let Some(joined) = tasks.join_next().await {
        if let Err(err) = joined
            && !err.is_cancelled()
        {
            eprintln!("xxt mcp 调用任务异常：{err}");
        }
    }
    if shared.failed.load(Ordering::SeqCst) {
        return Err(KernelError::internal("写 MCP stdout 失败"));
    }
    Ok(())
}

fn is_tool_call_message(value: &Value) -> bool {
    value.get("method").and_then(Value::as_str) == Some("tools/call")
}

fn classify_line(bytes: &[u8]) -> LineKind {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return LineKind::Control;
    };
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return LineKind::Control;
    };
    match &value {
        Value::Array(items) => {
            if items.iter().any(is_tool_call_message) {
                LineKind::ToolBatch
            } else {
                LineKind::Control
            }
        }
        other if is_tool_call_message(other) => LineKind::ToolSingle,
        _ => LineKind::Control,
    }
}

fn busy_response(bytes: &[u8]) -> Option<Value> {
    let text = std::str::from_utf8(bytes).ok()?;
    let value: Value = serde_json::from_str(text).ok()?;
    match value {
        Value::Array(items) => {
            let responses: Vec<Value> = items
                .into_iter()
                .filter_map(|item| {
                    let id = item.as_object()?.get("id")?.clone();
                    Some(rpc_error(id, INTERNAL_ERROR, BUSY_MESSAGE))
                })
                .collect();
            if responses.is_empty() {
                None
            } else {
                Some(Value::Array(responses))
            }
        }
        other => {
            let id = other.as_object()?.get("id")?.clone();
            Some(rpc_error(id, INTERNAL_ERROR, BUSY_MESSAGE))
        }
    }
}

async fn write_outcome(
    writer: &SharedWriter,
    failed: &Arc<AtomicBool>,
    shutdown_tx: &watch::Sender<bool>,
    response: Option<Value>,
) {
    let Some(response) = response else {
        return;
    };
    let Ok(line) = serde_json::to_string(&response) else {
        eprintln!("xxt mcp 序列化响应失败");
        failed.store(true, Ordering::SeqCst);
        let _ = shutdown_tx.send(true);
        return;
    };
    let writer = Arc::clone(writer);
    let spawned = tokio::task::spawn_blocking(move || -> io::Result<()> {
        let mut stdout = writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        stdout.write_all(line.as_bytes())?;
        stdout.write_all(b"\n")?;
        stdout.flush()
    })
    .await;
    if !matches!(spawned, Ok(Ok(()))) {
        failed.store(true, Ordering::SeqCst);
        let _ = shutdown_tx.send(true);
    }
}

async fn handle_line(
    server: &Arc<Server>,
    bytes: &[u8],
    tool_semaphore: &Arc<Semaphore>,
) -> Option<Value> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Some(rpc_error(
            Value::Null,
            PARSE_ERROR,
            "Parse error: 输入不是合法 UTF-8",
        ));
    };
    let value: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(_) => {
            return Some(rpc_error(
                Value::Null,
                PARSE_ERROR,
                "Parse error: 输入不是合法 JSON",
            ));
        }
    };
    match value {
        Value::Array(items) => handle_batch(server, items, tool_semaphore).await,
        other => handle_single(server, other).await,
    }
}

async fn handle_batch(
    server: &Arc<Server>,
    items: Vec<Value>,
    tool_semaphore: &Arc<Semaphore>,
) -> Option<Value> {
    if items.is_empty() {
        return Some(rpc_error(
            Value::Null,
            INVALID_REQUEST,
            "Invalid Request: batch 不能为空",
        ));
    }
    let mut set = JoinSet::new();
    let mut responses: Vec<(usize, Value)> = Vec::new();
    for (index, item) in items.into_iter().enumerate() {
        while set.len() >= MAX_INFLIGHT_TOOL_CALLS {
            if let Some(joined) = set.join_next().await {
                collect_batch_result(joined, &mut responses);
            } else {
                break;
            }
        }
        let permit = if is_tool_call_message(&item) {
            Some(
                Arc::clone(tool_semaphore)
                    .acquire_owned()
                    .await
                    .expect("MCP 工具信号量不应关闭"),
            )
        } else {
            None
        };
        let server = Arc::clone(server);
        set.spawn(async move {
            let _permit = permit;
            (index, handle_single(&server, item).await)
        });
    }
    while let Some(joined) = set.join_next().await {
        collect_batch_result(joined, &mut responses);
    }
    if responses.is_empty() {
        return None;
    }
    responses.sort_by_key(|(index, _)| *index);
    Some(Value::Array(
        responses
            .into_iter()
            .map(|(_, response)| response)
            .collect(),
    ))
}

fn collect_batch_result(
    joined: Result<(usize, Option<Value>), tokio::task::JoinError>,
    responses: &mut Vec<(usize, Value)>,
) {
    match joined {
        Ok((index, Some(response))) => responses.push((index, response)),
        Ok((_, None)) => {}
        Err(err) => eprintln!("xxt mcp batch 子任务异常：{err}"),
    }
}

async fn handle_single(server: &Arc<Server>, message: Value) -> Option<Value> {
    let Value::Object(object) = message else {
        return Some(rpc_error(
            Value::Null,
            INVALID_REQUEST,
            "Invalid Request: 消息必须是 JSON 对象",
        ));
    };
    let id_present = object.contains_key("id");
    let id_valid = matches!(
        object.get("id"),
        Some(Value::String(_) | Value::Number(_) | Value::Null)
    );
    if id_present && !id_valid {
        return Some(rpc_error(
            Value::Null,
            INVALID_REQUEST,
            "Invalid Request: id 必须是字符串、数字或 null",
        ));
    }
    let response_id = object.get("id").cloned().unwrap_or(Value::Null);
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(rpc_error(
            response_id,
            INVALID_REQUEST,
            "Invalid Request: jsonrpc 必须为 \"2.0\"",
        ));
    }
    let Some(Value::String(method)) = object.get("method") else {
        return Some(rpc_error(
            response_id,
            INVALID_REQUEST,
            "Invalid Request: method 必须是字符串",
        ));
    };
    if !id_present {
        return None;
    }
    let id = response_id;

    match method.as_str() {
        "initialize" | "ping" | "tools/list" | "tools/call" => {
            let params = match params_object(object.get("params")) {
                Ok(params) => params,
                Err(message) => return Some(rpc_error(id, INVALID_PARAMS, message)),
            };
            Some(match method.as_str() {
                "initialize" => match initialize_result(&params) {
                    Ok(result) => rpc_result(id, result),
                    Err(message) => rpc_error(id, INVALID_PARAMS, message),
                },
                "ping" | "notifications/initialized" => rpc_result(id, json!({})),
                "tools/list" => match server.catalog().await {
                    Ok(catalog) => rpc_result(id, json!({"tools": catalog.to_tools_json()})),
                    Err(err) => kernel_rpc_error(id, &err),
                },
                _ => tools_call(server, id, &params).await,
            })
        }
        "notifications/initialized" => Some(rpc_result(id, json!({}))),
        other => Some(rpc_error(
            id,
            METHOD_NOT_FOUND,
            format!("Method not found: {other}"),
        )),
    }
}

fn params_object(params: Option<&Value>) -> Result<Map<String, Value>, String> {
    match params {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(map)) => Ok(map.clone()),
        Some(_) => Err("Invalid params: params 必须是对象".to_string()),
    }
}

fn initialize_result(params: &Map<String, Value>) -> Result<Value, String> {
    let version = match params.get("protocolVersion") {
        None | Some(Value::Null) => LATEST_PROTOCOL_VERSION,
        Some(Value::String(requested)) => SUPPORTED_PROTOCOL_VERSIONS
            .iter()
            .find(|supported| **supported == requested.as_str())
            .copied()
            .unwrap_or(LATEST_PROTOCOL_VERSION),
        Some(_) => return Err("Invalid params: protocolVersion 必须是字符串".to_string()),
    };
    Ok(json!({
        "protocolVersion": version,
        "capabilities": {"tools": {"listChanged": false}},
        "serverInfo": {"name": "xxt", "version": env!("CARGO_PKG_VERSION")},
        "instructions": INSTRUCTIONS,
    }))
}

async fn tools_call(server: &Arc<Server>, id: Value, params: &Map<String, Value>) -> Value {
    let name = match params.get("name") {
        Some(Value::String(name)) if !name.trim().is_empty() => name.clone(),
        _ => {
            return rpc_error(
                id,
                INVALID_PARAMS,
                "Invalid params: tools/call 需要非空字符串 name",
            );
        }
    };
    let arguments = match params.get("arguments") {
        None | Some(Value::Null) => Value::Object(Map::new()),
        Some(Value::Object(map)) => Value::Object(map.clone()),
        Some(_) => return rpc_error(id, INVALID_PARAMS, "Invalid params: arguments 必须是对象"),
    };
    if let Err(err) = server.preflight_remote_args(&name, &arguments) {
        return rpc_result(id, tool_error_result(&err));
    }
    let command_id = match server.tool_id(&name).await {
        Ok(Some(id)) => id,
        Ok(None) => return rpc_error(id, INVALID_PARAMS, format!("Unknown tool: {name}")),
        Err(err) => return rpc_result(id, tool_error_result(&err)),
    };
    match server.invoke(&command_id, arguments).await {
        Ok(value) => rpc_result(id, tool_result(&value, false)),
        Err(err) => rpc_result(id, tool_error_result(&err)),
    }
}

fn tool_result(value: &Value, is_error: bool) -> Value {
    let text = serde_json::to_string(value).unwrap_or_else(|_| "null".to_string());
    json!({
        "content": [{"type": "text", "text": text}],
        "isError": is_error,
    })
}

fn tool_error_result(err: &KernelError) -> Value {
    let envelope = err.envelope();
    let text = serde_json::to_string(&envelope)
        .unwrap_or_else(|_| "{\"schema_version\":\"xxt.error/v1\",\"ok\":false}".to_string());
    json!({
        "content": [{"type": "text", "text": text}],
        "isError": true,
    })
}

fn kernel_rpc_error(id: Value, err: &KernelError) -> Value {
    rpc_error(id, INTERNAL_ERROR, err.message())
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn rpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message.into()},
    })
}

enum LineEvent {
    Line(Vec<u8>),
    TooLong,
    Eof,
}

struct LineReader<R> {
    reader: R,
    finished: bool,
}

impl<R: std::io::BufRead> LineReader<R> {
    fn new(reader: R) -> Self {
        Self {
            reader,
            finished: false,
        }
    }

    fn next_line(&mut self) -> io::Result<LineEvent> {
        if self.finished {
            return Ok(LineEvent::Eof);
        }
        let mut line = Vec::new();
        let mut too_long = false;
        loop {
            let available = self.reader.fill_buf()?;
            if available.is_empty() {
                self.finished = true;
                if too_long {
                    return Ok(LineEvent::TooLong);
                }
                return Ok(if line.is_empty() {
                    LineEvent::Eof
                } else {
                    LineEvent::Line(line)
                });
            }
            let (chunk_len, consumed, newline) = match available.iter().position(|&b| b == b'\n') {
                Some(pos) => (pos, pos + 1, true),
                None => (available.len(), available.len(), false),
            };
            if !too_long {
                if line.len().saturating_add(chunk_len) > MAX_LINE_BYTES {
                    too_long = true;
                    line.clear();
                } else {
                    line.extend_from_slice(&available[..chunk_len]);
                }
            }
            self.reader.consume(consumed);
            if newline {
                return Ok(if too_long {
                    LineEvent::TooLong
                } else {
                    LineEvent::Line(line)
                });
            }
        }
    }
}
