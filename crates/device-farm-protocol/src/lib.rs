//! Device Farm Protocol — shared frame types, NAL units, input events & telemetry.
//!
//! Wire format: every WebSocket binary frame starts with a 1-byte tag, followed by
//! the payload. The protocol is designed for minimal overhead on hot paths:
//! video relay (device → user) and touch/key injection (user → device).

pub mod codec;
pub mod dev_settings;
pub mod frame;
pub mod models;
pub mod types;
pub mod wan;

pub use frame::Frame;
pub use models::{apple_marketing_name, display_model_name};
pub use types::*;
