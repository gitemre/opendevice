//! Remote-farm relay server: agent registration, ephemeral offers/claims, and
//! opaque encrypted frame relay.

pub mod config;
pub mod state;
pub mod ws;

pub use config::{RelayConfig, TrustedProxyHeader};
pub use state::{RelayState, new_state};
pub use ws::router;
