//! daemon 与前端之间的本机 IPC。

pub mod error;
pub mod protocol;
pub mod transport;

pub use self::error::{IpcError, Result};
pub use self::protocol::{ClientMsg, DaemonInfo, ErrorBody, ServerMsg};
pub use self::transport::{EventHub, Handler, IpcClient, IpcConnection, serve};
