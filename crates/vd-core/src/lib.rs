//! 核心库：数据模型、引擎抽象、凭据、下载器、ffmpeg 合成、任务编排。

pub mod auth;
pub mod download;
pub mod engine;
pub mod error;
pub mod http;
pub mod media;
pub mod model;
pub mod paths;
pub mod task;

pub use engine::{Downloader, Engine};
pub use error::{Result, VdError};
pub use model::{
    AudioOutput, Container, DownloadOptions, MediaFormat, MediaInfo, Selection, Site, StreamKind,
};
