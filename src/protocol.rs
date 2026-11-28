use std::io;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

pub(crate) const VERSION: u32 = 1;
pub(crate) const HEARTBEAT: Duration = Duration::from_secs(60);
// macOS already limits the argv passed to exec. Leave room for JSON escaping and metadata.
const MAX_FRAME: usize = 2 * 1024 * 1024;
// A status entry includes the request's strings plus the daemon's metadata.
const MAX_REQUEST_FRAME: usize = MAX_FRAME - 1024;
pub(crate) const STARTED_PREFIX: &[u8] = b"{\"type\":\"started\",\"pgid\":";

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ClientMessage {
    Hello {
        v: u32,
    },
    Request(Request),
    Started {
        pgid: i32,
        #[serde(default)]
        control: bool,
        #[serde(default)]
        cliff_control: bool,
    },
    GroupReady {
        serial: u64,
    },
    GroupControlled {
        serial: u64,
        applied: bool,
    },
    Exiting,
    ExitThawed,
    Done {
        exit: i32,
        peak: u64,
    },
    Cancel,
    Status,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Request {
    pub(crate) mem: Option<u64>,
    pub(crate) enqueued_at: u64,
    pub(crate) cwd: String,
    pub(crate) argv: Vec<String>,
    pub(crate) attempt: u32,
    pub(crate) at_head: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) previous_peak: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    Waiting,
    Running,
    Frozen,
    Orphan,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GroupAction {
    Freeze,
    Resume,
    #[serde(skip)]
    CliffKill,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Reason {
    Memory,
    Head,
    Pressure,
    Measurement,
    Brake,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum DaemonMessage {
    Welcome {
        v: u32,
    },
    Accepted {
        mem: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous_peak: Option<u64>,
    },
    State {
        state: State,
        reason: Reason,
        position: usize,
        need: u64,
        free: u64,
    },
    Grant {
        id: u64,
        nice: u8,
    },
    PrepareGroup {
        serial: u64,
    },
    ControlGroup {
        serial: u64,
        action: GroupAction,
    },
    FrozenHeartbeat {
        elapsed: u64,
        position: usize,
    },
    ExitAcknowledged,
    CliffKill {
        serial: u64,
        attempt: u32,
        max_attempts: u32,
    },
    Finished {
        peak: u64,
    },
    Status {
        jobs: Vec<JobStatus>,
    },
    StatusEnd,
    Refused {
        message: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct JobStatus {
    pub(crate) id: u64,
    pub(crate) state: State,
    pub(crate) request: u64,
    pub(crate) reservation: u64,
    pub(crate) footprint: Option<u64>,
    pub(crate) wait_time: u64,
    pub(crate) attempt: u32,
    pub(crate) cwd: String,
    pub(crate) command: Vec<String>,
    pub(crate) cpu_seconds: Option<f64>,
}

pub(crate) fn timestamp(now: SystemTime) -> u64 {
    u64::try_from(
        now.duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

pub(crate) struct Frame {
    bytes: Vec<u8>,
    limit: usize,
}

impl Default for Frame {
    fn default() -> Self {
        Self {
            bytes: Vec::new(),
            limit: MAX_FRAME,
        }
    }
}

impl Frame {
    pub(crate) fn requests() -> Self {
        Self {
            bytes: Vec::new(),
            limit: MAX_REQUEST_FRAME,
        }
    }

    // A cancelled read keeps bytes already consumed, so select! can resume the same frame.
    pub(crate) async fn read<T: DeserializeOwned>(
        &mut self,
        reader: &mut (impl AsyncBufRead + Unpin),
    ) -> io::Result<Option<T>> {
        loop {
            let available = reader.fill_buf().await?;
            if available.is_empty() {
                return if self.bytes.is_empty() {
                    Ok(None)
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "incomplete protocol frame",
                    ))
                };
            }
            let end = available.iter().position(|byte| *byte == b'\n');
            let count = end.map_or(available.len(), |index| index + 1);
            if self.bytes.len() + count > self.limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "protocol frame too large",
                ));
            }
            self.bytes.extend_from_slice(&available[..count]);
            reader.consume(count);
            if end.is_some() {
                let result = serde_json::from_slice(&self.bytes).map_err(io::Error::other);
                self.bytes.clear();
                return result.map(Some);
            }
        }
    }
}

pub(crate) async fn send(
    writer: &mut (impl AsyncWrite + Unpin),
    message: &impl Serialize,
) -> io::Result<()> {
    let mut data = serde_json::to_vec(message).map_err(io::Error::other)?;
    data.push(b'\n');
    if data.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "protocol frame too large",
        ));
    }
    writer.write_all(&data).await
}
