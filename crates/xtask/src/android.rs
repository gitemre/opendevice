//! Shared Android SDK discovery for host-side xtask helpers.

use std::path::PathBuf;

use crate::util;

pub fn sdk() -> PathBuf {
    if let Some(value) = util::env_opt("ANDROID_HOME") {
        return PathBuf::from(value);
    }
    if let Some(value) = util::env_opt("ANDROID_SDK_ROOT") {
        return PathBuf::from(value);
    }
    util::home_dir().join("Library/Android/sdk")
}
