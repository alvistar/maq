use std::fmt::Write as _;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{ffi::OsStr, fmt, io};

use serde::{
    Deserialize, Serialize,
    de::{self, DeserializeOwned},
};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

pub(crate) const VERSION: u32 = 2;
pub(crate) const PREVIOUS_VERSION: u32 = VERSION - 1;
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
    Redeclare(Redeclaration),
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
    pub(crate) cwd: WireString,
    pub(crate) argv: Vec<WireString>,
    pub(crate) attempt: u32,
    pub(crate) at_head: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) previous_peak: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Redeclaration {
    #[serde(flatten)]
    pub(crate) request: Request,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pgid: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) started_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) start_order: Option<RecordedOrder>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) enqueue_order: Option<RecordedOrder>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) exiting: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) cliff_control: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct RecordedOrder {
    pub(crate) epoch: u64,
    pub(crate) index: u64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(crate) enum WireString {
    Text(String),
    Bytes {
        #[serde(deserialize_with = "parse_hex")]
        hex: String,
    },
}

fn parse_hex<'de, D: serde::Deserializer<'de>>(input: D) -> Result<String, D::Error> {
    let hex = String::deserialize(input)?;
    if !hex.len().is_multiple_of(2) || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(de::Error::custom("expected paired hexadecimal digits"));
    }
    Ok(hex)
}

impl From<&OsStr> for WireString {
    fn from(value: &OsStr) -> Self {
        if let Some(text) = value.to_str() {
            Self::Text(text.to_owned())
        } else {
            let bytes = value.as_encoded_bytes();
            let mut hex = String::with_capacity(bytes.len() * 2);
            for byte in bytes {
                let _ = write!(hex, "{byte:02x}");
            }
            Self::Bytes { hex }
        }
    }
}

impl fmt::Debug for WireString {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(text) => fmt::Debug::fmt(text, output),
            Self::Bytes { hex } => {
                output.write_str("b\"")?;
                for start in (0..hex.len()).step_by(2) {
                    write!(output, "\\x{}", &hex[start..start + 2])?;
                }
                output.write_str("\"")
            }
        }
    }
}

impl WireString {
    fn downgrade(&mut self) {
        if let Self::Bytes { hex } = self {
            *self = Self::Text(format!("hex:{hex}"));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    Waiting,
    Running,
    Frozen,
    Orphan,
    Lingering,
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
    Restart,
    #[serde(other)]
    Unknown,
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
        enqueue_order: Option<RecordedOrder>,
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
    StartedRecorded {
        order: RecordedOrder,
    },
    PrepareGroup {
        serial: u64,
    },
    ControlGroup {
        serial: u64,
        action: GroupAction,
        /// Shared-clock deadline (`ffi::shared_clock`): the client refuses the action from then on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires: Option<u64>,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires: Option<u64>,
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
    /// Internal to the daemon: its session closes the client's connection. Never on the wire.
    #[serde(skip)]
    Close,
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
    pub(crate) cwd: WireString,
    pub(crate) command: Vec<WireString>,
    pub(crate) cpu_seconds: Option<f64>,
}

impl JobStatus {
    pub(crate) fn downgrade(&mut self) {
        if self.state == State::Lingering {
            self.state = State::Orphan;
        }
        self.cwd.downgrade();
        for argument in &mut self.command {
            argument.downgrade();
        }
    }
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
                let result = serde_json::from_slice(&self.bytes)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error));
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
