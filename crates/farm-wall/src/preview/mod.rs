//! `/ws/preview` and `/ws/stream` subscriptions: one WebSocket per wall tile.
//!
//! A dedicated thread drives a small tokio runtime; each connection runs as
//! a task that parses protocol frames, updates shared per-device state,
//! forwards queued input and wakes the UI. The UI thread never blocks on the
//! network.

#![allow(unused_imports)]

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use device_farm_protocol::{
    Frame, StreamInfo,
    frame::VideoNal,
    types::{ControlMsg, DevSettingValue, EncoderHint},
};
use futures_util::{SinkExt, StreamExt};
use rune::{NativeSurface, Waker};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;

use crate::capture::{ActiveRecorder, FinishedRecording};
use crate::decode::{FrameSnapshotSlot, VideoCodec, VideoDecoder};
use crate::metrics::{MediaMetrics, StatsWindow};
use crate::relay::{
    self, RelayEvent, RelayScope, RelayStats, RelayStatus, RelayTarget, RelayTransport,
};

/// Reconnect delay after a close or failure.
const RECONNECT_DELAY: Duration = Duration::from_millis(1500);
/// Frame counters wake the UI at most this often; status changes wake at once.
const FRAME_WAKE_INTERVAL: Duration = Duration::from_millis(500);
/// Input frames buffered per device before the UI starts dropping them.
const INPUT_QUEUE: usize = 32;
/// WS close code the server uses when a device is busy (try again later).
const CLOSE_TRY_AGAIN: u16 = 1013;

mod runtime;
mod state;
#[cfg(test)]
mod tests;

use runtime::*;
pub use state::*;
