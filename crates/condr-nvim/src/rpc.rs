//! Pure-Rust asynchronous MessagePack-RPC 2.0 client for `nvim --headless --embed`.
//!
//! Uses `rmpv` over the child process's `stdin`/`stdout` pipes with a dedicated reader
//! task dispatching responses to waiting callers and forwarding Neovim notifications to
//! an async channel.

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rmpv::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::{Mutex, mpsc, oneshot};

/// An incoming MessagePack-RPC notification emitted by Neovim (`[2, method, params]`).
#[derive(Clone, Debug)]
pub(crate) struct RpcNotification {
    pub method: String,
    pub params: Vec<Value>,
}

/// Errors from the MessagePack-RPC transport or Neovim API responses.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RpcError {
    Io(String),
    Encode(String),
    Timeout(String),
    Closed,
    Nvim(String),
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(msg) => write!(f, "RPC I/O error: {msg}"),
            Self::Encode(msg) => write!(f, "RPC encode error: {msg}"),
            Self::Timeout(method) => write!(f, "RPC call timed out: {method}"),
            Self::Closed => write!(f, "Neovim RPC channel closed"),
            Self::Nvim(msg) => write!(f, "Neovim error: {msg}"),
        }
    }
}

impl std::error::Error for RpcError {}

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>>>;

/// Asynchronous MessagePack-RPC client connected to a headless Neovim subprocess.
pub(crate) struct RpcClient {
    next_id: AtomicU64,
    stdin: Arc<Mutex<ChildStdin>>,
    pending: PendingMap,
    child: Mutex<Option<Child>>,
    request_timeout: Duration,
}

impl RpcClient {
    /// Wraps a spawned `nvim --headless --embed` child process and starts the background
    /// reader task, returning the client and the notification receiver.
    pub fn start(
        mut child: Child,
        request_timeout: Duration,
    ) -> Result<(Self, mpsc::UnboundedReceiver<RpcNotification>), RpcError> {
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| RpcError::Io("nvim stdin pipe unavailable".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| RpcError::Io("nvim stdout pipe unavailable".into()))?;

        let stdin = Arc::new(Mutex::new(stdin));
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let (notify_tx, notify_rx) = mpsc::unbounded_channel();

        let reader_pending = Arc::clone(&pending);
        let reader_stdin = Arc::clone(&stdin);
        tokio::spawn(async move {
            read_loop(stdout, reader_stdin, reader_pending, notify_tx).await;
        });

        Ok((
            Self {
                next_id: AtomicU64::new(1),
                stdin,
                pending,
                child: Mutex::new(Some(child)),
                request_timeout,
            },
            notify_rx,
        ))
    }

    /// Sends a MessagePack-RPC request (`[0, msgid, method, params]`) and awaits its reply.
    pub async fn request(&self, method: &str, params: Vec<Value>) -> Result<Value, RpcError> {
        let msgid = self.next_id.fetch_add(1, Ordering::Relaxed);
        let frame = Value::Array(vec![
            Value::from(0u64),
            Value::from(msgid),
            Value::from(method),
            Value::Array(params),
        ]);

        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(msgid, tx);

        if let Err(err) = write_value(&self.stdin, &frame).await {
            self.pending.lock().await.remove(&msgid);
            return Err(err);
        }

        match tokio::time::timeout(self.request_timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(RpcError::Closed),
            Err(_) => {
                self.pending.lock().await.remove(&msgid);
                Err(RpcError::Timeout(method.to_owned()))
            }
        }
    }

    /// Sends a fire-and-forget notification (`[2, method, params]`).
    #[allow(dead_code)]
    pub async fn notify(&self, method: &str, params: Vec<Value>) -> Result<(), RpcError> {
        let frame = Value::Array(vec![
            Value::from(2u64),
            Value::from(method),
            Value::Array(params),
        ]);
        write_value(&self.stdin, &frame).await
    }

    /// Gracefully terminates the headless Neovim subprocess.
    pub async fn shutdown(&self) {
        let _ = self
            .request("nvim_command", vec![Value::from("qa!")])
            .await;
        if let Some(mut child) = self.child.lock().await.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            let _ = child.kill().await;
        }
    }
}

async fn write_value(stdin: &Arc<Mutex<ChildStdin>>, value: &Value) -> Result<(), RpcError> {
    let mut bytes = Vec::with_capacity(128);
    rmpv::encode::write_value(&mut bytes, value)
        .map_err(|err| RpcError::Encode(err.to_string()))?;
    let mut writer = stdin.lock().await;
    writer
        .write_all(&bytes)
        .await
        .map_err(|err| RpcError::Io(err.to_string()))?;
    writer
        .flush()
        .await
        .map_err(|err| RpcError::Io(err.to_string()))?;
    Ok(())
}

async fn read_loop(
    stdout: ChildStdout,
    stdin: Arc<Mutex<ChildStdin>>,
    pending: PendingMap,
    notify_tx: mpsc::UnboundedSender<RpcNotification>,
) {
    let mut reader = BufReader::new(stdout);
    let mut buffer: Vec<u8> = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];

    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                buffer.extend_from_slice(&chunk[..n]);
                if !drain_frames(&mut buffer, &stdin, &pending, &notify_tx).await {
                    break;
                }
            }
            Err(err) => {
                tracing::debug!("condr-nvim stdout read ended: {err}");
                break;
            }
        }
    }

    // Fail any in-flight requests cleanly when Neovim exits.
    let mut map = pending.lock().await;
    for (_, sender) in map.drain() {
        let _ = sender.send(Err(RpcError::Closed));
    }
}

async fn drain_frames(
    buffer: &mut Vec<u8>,
    stdin: &Arc<Mutex<ChildStdin>>,
    pending: &PendingMap,
    notify_tx: &mpsc::UnboundedSender<RpcNotification>,
) -> bool {
    let mut consumed = 0usize;
    loop {
        if consumed >= buffer.len() {
            break;
        }
        let mut cursor = Cursor::new(&buffer[consumed..]);
        match rmpv::decode::read_value(&mut cursor) {
            Ok(value) => {
                consumed += cursor.position() as usize;
                dispatch_frame(value, stdin, pending, notify_tx).await;
            }
            Err(rmpv::decode::Error::InvalidMarkerRead(ref err))
            | Err(rmpv::decode::Error::InvalidDataRead(ref err))
                if err.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                // Incomplete MessagePack frame; wait for the next stdout chunk.
                break;
            }
            Err(err) => {
                tracing::warn!("condr-nvim failed to decode MessagePack frame: {err}");
                buffer.clear();
                return false;
            }
        }
    }
    if consumed > 0 {
        buffer.drain(..consumed);
    }
    true
}

async fn dispatch_frame(
    frame: Value,
    stdin: &Arc<Mutex<ChildStdin>>,
    pending: &PendingMap,
    notify_tx: &mpsc::UnboundedSender<RpcNotification>,
) {
    let Some(items) = frame.as_array() else {
        return;
    };
    let Some(kind) = items.first().and_then(Value::as_u64) else {
        return;
    };
    match kind {
        // Response: [1, msgid, error, result]
        1 if items.len() >= 4 => {
            let Some(msgid) = items[1].as_u64() else {
                return;
            };
            let outcome = if items[2].is_nil() {
                Ok(items[3].clone())
            } else {
                Err(RpcError::Nvim(format!("{}", items[2])))
            };
            if let Some(sender) = pending.lock().await.remove(&msgid) {
                let _ = sender.send(outcome);
            }
        }
        // Notification: [2, method, params]
        2 if items.len() >= 3 => {
            let Some(method) = items[1].as_str() else {
                return;
            };
            let params = items[2].as_array().cloned().unwrap_or_default();
            let _ = notify_tx.send(RpcNotification {
                method: method.to_owned(),
                params,
            });
        }
        // Incoming request from Neovim: [0, msgid, method, params] -> reply nil cleanly.
        0 if items.len() >= 2 => {
            if let Some(msgid) = items[1].as_u64() {
                let reply = Value::Array(vec![
                    Value::from(1u64),
                    Value::from(msgid),
                    Value::Nil,
                    Value::Nil,
                ]);
                let _ = write_value(stdin, &reply).await;
            }
        }
        _ => {}
    }
}
