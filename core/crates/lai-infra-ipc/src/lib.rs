//! IPC infrastructure (port of `lai_core.infrastructure.ipc`): length-prefixed framing, a codec
//! that validates frames against the checked-in JSON Schemas before decoding them into
//! `lai_contracts::ipc` envelopes, the per-launch auth token file, the Unix-socket server and an
//! async client (CLI `ping` / `health`, tests).

pub mod auth_token;
pub mod client;
pub mod codec;
pub mod framing;
pub mod server;

pub use auth_token::{
    generate_token, read_token_file, remove_token_file, write_token_file, SecretToken,
};
pub use client::{ClientError, ConnectOptions, IpcClient, RemoteError};
pub use codec::IpcCodec;
pub use framing::{encode_frame, read_frame, FrameError};
pub use server::{DisconnectListener, UnixSocketIpcServer};
