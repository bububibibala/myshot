use crate::image_buf::runtime_dir;
use crate::Result;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DaemonRequest {
    Ping,
    TriggerCapture,
    TriggerPinClipboard,
    OpenSettings,
    SetClipboardPng { file_path: PathBuf },
    GetClipboardPng,
    RegisterPin {
        pin_id: String,
        pid: u32,
        socket_path: PathBuf,
    },
    UnregisterPin { pin_id: String },
    UpdatePinPassThrough { pin_id: String, enabled: bool },
    ToggleAllPassThrough,
    RestoreAllPassThrough,
    ReloadConfig,
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DaemonResponse {
    Ok,
    ClipboardPng { file_path: Option<PathBuf> },
    Error(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PinControlMsg {
    SetPassThrough(bool),
    Close,
}

pub fn daemon_socket_path() -> Result<PathBuf> {
    Ok(runtime_dir()?.join("daemon.sock"))
}

pub fn pin_socket_path(pin_id: &str) -> Result<PathBuf> {
    Ok(runtime_dir()?.join(format!("pin_{pin_id}.sock")))
}

pub fn send_daemon_request(req: &DaemonRequest) -> Result<DaemonResponse> {
    let sock = daemon_socket_path()?;
    let mut stream = UnixStream::connect(&sock)?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;

    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    reader.read_line(&mut resp_line)?;
    let resp: DaemonResponse = serde_json::from_str(resp_line.trim())?;
    Ok(resp)
}

pub fn send_pin_command(socket_path: &PathBuf, msg: &PinControlMsg) -> Result<()> {
    let mut stream = UnixStream::connect(socket_path)?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    let mut line = serde_json::to_string(msg)?;
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    stream.flush()?;
    Ok(())
}
