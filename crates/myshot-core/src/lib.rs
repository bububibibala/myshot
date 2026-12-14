pub mod backend;
pub mod config;
pub mod geometry;
pub mod gnome_ext;
pub mod image_buf;
pub mod ipc;
pub mod stitch;
pub mod wayland_capture;
pub mod x11_capture;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum MyShotError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("X11 connection error: {0}")]
    X11Connect(#[from] x11rb::errors::ConnectError),
    #[error("X11 protocol error: {0}")]
    X11Reply(#[from] x11rb::errors::ReplyError),
    #[error("X11 send error: {0}")]
    X11Conn(#[from] x11rb::errors::ConnectionError),
    #[error("X11 ID error: {0}")]
    X11ReplyOrId(#[from] x11rb::errors::ReplyOrIdError),
    #[error("Config parse error: {0}")]
    TomlDe(#[from] toml::de::Error),
    #[error("Config serialize error: {0}")]
    TomlSer(#[from] toml::ser::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("PNG encoding error: {0}")]
    PngEncode(#[from] png::EncodingError),
    #[error("PNG decoding error: {0}")]
    PngDecode(#[from] png::DecodingError),
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, MyShotError>;
