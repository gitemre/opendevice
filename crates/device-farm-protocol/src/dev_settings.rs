//! Whitelisted Android developer settings shared by the wall and the agent.
//!
//! This catalog is the **only** surface the farm exposes for developer
//! settings: there is no arbitrary shell. Every entry is code-defined with a
//! stable key, a human label, the values it accepts, and the exact `adb`
//! argument vector to read/write it. The agent validates a request against
//! this table before running anything; the wall renders its rows from it.
//!
//! Argument vectors start after the `adb` binary (and after `-s <serial>`,
//! which the agent prepends): `["shell", "settings", "put", ...]`.

use crate::types::Platform;

/// A group of related settings, used to lay out the wall panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DevSettingGroup {
    Touch,
    Animation,
    Display,
    Debug,
    System,
}

impl DevSettingGroup {
    /// Short heading shown in the wall panel.
    pub fn label(self) -> &'static str {
        match self {
            Self::Touch => "Touch",
            Self::Animation => "Animation",
            Self::Display => "Display",
            Self::Debug => "Debug",
            Self::System => "System",
        }
    }
}

/// One accepted value for an entry, with a short UI label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DevSettingChoice {
    pub value: &'static str,
    pub label: &'static str,
}

/// One whitelisted developer setting.
#[derive(Debug)]
pub struct DevSettingEntry {
    /// Stable wire key (`DevSettingAction::Set { key, .. }`).
    pub key: &'static str,
    /// Human label for the wall panel.
    pub label: &'static str,
    pub group: DevSettingGroup,
    /// One-line explanation of what the setting does.
    pub help: &'static str,
    /// Accepted values. Empty means the entry is read-only.
    pub choices: &'static [DevSettingChoice],
    /// `adb` argv (after the binary/serial) that prints the current value.
    pub read_argv: &'static [&'static str],
    /// `adb` argv templates that apply a value. Usually one command; an entry
    /// that needs several steps (for example a mode plus an enable flag) lists
    /// them in execution order. `{value}` is substituted with an accepted
    /// choice.
    pub write_argv: &'static [&'static [&'static str]],
    /// Value restored by the generic reset when [`Self::reset_argv`] is unset.
    pub default_value: &'static str,
    /// Value applied by the QA preset, if the preset touches this entry.
    pub qa_value: Option<&'static str>,
    /// Explicit command for reset when a plain value write is not enough
    /// (`wm density reset`).
    pub reset_argv: Option<&'static [&'static str]>,
    /// The entry can cut the farm's own connection; the wall marks it.
    pub danger: bool,
    /// Platforms that support this developer setting.
    pub platforms: &'static [Platform],
}

impl DevSettingEntry {
    /// Whether `platform` supports this developer setting.
    pub fn supported_on(&self, platform: Platform) -> bool {
        self.platforms.contains(&platform)
    }

    /// Whether this entry can be written (read-only entries have no choices).
    pub fn writable(&self) -> bool {
        !self.write_argv.is_empty()
    }

    /// Whether `value` is one of the entry's accepted values.
    pub fn allows(&self, value: &str) -> bool {
        self.choices.iter().any(|choice| choice.value == value)
    }

    /// The choice metadata for `value`, if accepted.
    pub fn choice(&self, value: &str) -> Option<&'static DevSettingChoice> {
        self.choices.iter().find(|choice| choice.value == value)
    }

    /// The short UI label for `value` (`value` itself when unknown).
    pub fn value_label<'a>(&self, value: &'a str) -> &'a str {
        self.choice(value).map_or(value, |choice| choice.label)
    }
}

/// Look up a catalog entry by its stable key.
pub fn entry(key: &str) -> Option<&'static DevSettingEntry> {
    CATALOG.iter().find(|entry| entry.key == key)
}

/// Returns only the developer settings supported on `platform`.
pub fn catalog_for(platform: Platform) -> impl Iterator<Item = &'static DevSettingEntry> {
    CATALOG
        .iter()
        .filter(move |entry| entry.supported_on(platform))
}

/// Canonical wire value for a raw device reading.
///
/// Android stores numbers as strings (`"1.0"`), so a reading that matches a
/// choice numerically is replaced by that choice's canonical value. Empty and
/// `"null"` readings (the setting is unset) become `None`.
pub fn canonical_value(entry: &DevSettingEntry, raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.eq_ignore_ascii_case("null") {
        return None;
    }
    if let Ok(reading) = raw.parse::<f64>()
        && let Some(choice) = entry.choices.iter().find(|choice| {
            choice
                .value
                .parse::<f64>()
                .is_ok_and(|value| (value - reading).abs() < 1e-6)
        })
    {
        return Some(choice.value.to_string());
    }
    Some(raw.to_string())
}

const OFF_ON: &[DevSettingChoice] = &[
    DevSettingChoice {
        value: "0",
        label: "Off",
    },
    DevSettingChoice {
        value: "1",
        label: "On",
    },
];

const ANIMATION_SPEEDS: &[DevSettingChoice] = &[
    DevSettingChoice {
        value: "0",
        label: "off",
    },
    DevSettingChoice {
        value: "0.5",
        label: "0.5x",
    },
    DevSettingChoice {
        value: "1",
        label: "1x",
    },
    DevSettingChoice {
        value: "2",
        label: "2x",
    },
];

const FONT_SCALES: &[DevSettingChoice] = &[
    DevSettingChoice {
        value: "0.85",
        label: "small",
    },
    DevSettingChoice {
        value: "1",
        label: "default",
    },
    DevSettingChoice {
        value: "1.15",
        label: "large",
    },
    DevSettingChoice {
        value: "1.3",
        label: "largest",
    },
];

const DENSITIES: &[DevSettingChoice] = &[
    DevSettingChoice {
        value: "320",
        label: "320 dpi",
    },
    DevSettingChoice {
        value: "420",
        label: "420 dpi",
    },
    DevSettingChoice {
        value: "480",
        label: "480 dpi",
    },
];

const STAY_AWAKE: &[DevSettingChoice] = &[
    DevSettingChoice {
        value: "0",
        label: "Off",
    },
    DevSettingChoice {
        value: "3",
        label: "AC+USB",
    },
    DevSettingChoice {
        value: "7",
        label: "Any charger",
    },
    DevSettingChoice {
        value: "15",
        label: "All (dock)",
    },
];

const ANDROID_PLATFORMS: &[Platform] = &[Platform::Android, Platform::EmulatorAndroid];

/// The whole whitelist: what the Dev panel shows and what the agent accepts.
pub const CATALOG: &[DevSettingEntry] = &[
    DevSettingEntry {
        key: "show_touches",
        label: "Show taps",
        group: DevSettingGroup::Touch,
        help: "Draws a dot where the screen is touched (great for demo videos).",
        choices: OFF_ON,
        read_argv: &["shell", "settings", "get", "system", "show_touches"],
        write_argv: &[&[
            "shell",
            "settings",
            "put",
            "system",
            "show_touches",
            "{value}",
        ]],
        default_value: "0",
        qa_value: Some("1"),
        reset_argv: None,
        danger: false,
        platforms: ANDROID_PLATFORMS,
    },
    DevSettingEntry {
        key: "pointer_location",
        label: "Pointer location",
        group: DevSettingGroup::Touch,
        help: "Overlay with the pointer coordinates and a movement trail.",
        choices: OFF_ON,
        read_argv: &["shell", "settings", "get", "system", "pointer_location"],
        write_argv: &[&[
            "shell",
            "settings",
            "put",
            "system",
            "pointer_location",
            "{value}",
        ]],
        default_value: "0",
        qa_value: None,
        reset_argv: None,
        danger: false,
        platforms: ANDROID_PLATFORMS,
    },
    DevSettingEntry {
        key: "window_animation_scale",
        label: "Window animations",
        group: DevSettingGroup::Animation,
        help: "Speed of window open/close animations.",
        choices: ANIMATION_SPEEDS,
        read_argv: &[
            "shell",
            "settings",
            "get",
            "global",
            "window_animation_scale",
        ],
        write_argv: &[&[
            "shell",
            "settings",
            "put",
            "global",
            "window_animation_scale",
            "{value}",
        ]],
        default_value: "1",
        qa_value: Some("0"),
        reset_argv: None,
        danger: false,
        platforms: ANDROID_PLATFORMS,
    },
    DevSettingEntry {
        key: "transition_animation_scale",
        label: "Transition animations",
        group: DevSettingGroup::Animation,
        help: "Speed of activity transition animations.",
        choices: ANIMATION_SPEEDS,
        read_argv: &[
            "shell",
            "settings",
            "get",
            "global",
            "transition_animation_scale",
        ],
        write_argv: &[&[
            "shell",
            "settings",
            "put",
            "global",
            "transition_animation_scale",
            "{value}",
        ]],
        default_value: "1",
        qa_value: Some("0"),
        reset_argv: None,
        danger: false,
        platforms: ANDROID_PLATFORMS,
    },
    DevSettingEntry {
        key: "animator_duration_scale",
        label: "Animator duration",
        group: DevSettingGroup::Animation,
        help: "Speed of property animators (also disables most in-app animations).",
        choices: ANIMATION_SPEEDS,
        read_argv: &[
            "shell",
            "settings",
            "get",
            "global",
            "animator_duration_scale",
        ],
        write_argv: &[&[
            "shell",
            "settings",
            "put",
            "global",
            "animator_duration_scale",
            "{value}",
        ]],
        default_value: "1",
        qa_value: Some("0"),
        reset_argv: None,
        danger: false,
        platforms: ANDROID_PLATFORMS,
    },
    DevSettingEntry {
        key: "font_scale",
        label: "Font scale",
        group: DevSettingGroup::Display,
        help: "System font size; apps usually pick it up on their next screen.",
        choices: FONT_SCALES,
        read_argv: &["shell", "settings", "get", "system", "font_scale"],
        write_argv: &[&[
            "shell",
            "settings",
            "put",
            "system",
            "font_scale",
            "{value}",
        ]],
        default_value: "1",
        qa_value: None,
        reset_argv: None,
        danger: false,
        platforms: ANDROID_PLATFORMS,
    },
    DevSettingEntry {
        key: "grayscale",
        label: "Grayscale",
        group: DevSettingGroup::Display,
        help: "Enables the monochromacy display correction (AOSP color correction).",
        choices: OFF_ON,
        read_argv: &[
            "shell",
            "settings",
            "get",
            "secure",
            "accessibility_display_daltonizer_enabled",
        ],
        // Two steps: pick monochromacy, then enable color correction.
        write_argv: &[
            &[
                "shell",
                "settings",
                "put",
                "secure",
                "accessibility_display_daltonizer",
                "0",
            ],
            &[
                "shell",
                "settings",
                "put",
                "secure",
                "accessibility_display_daltonizer_enabled",
                "{value}",
            ],
        ],
        default_value: "0",
        qa_value: None,
        reset_argv: None,
        danger: false,
        platforms: ANDROID_PLATFORMS,
    },
    DevSettingEntry {
        key: "display_density",
        label: "Display density",
        group: DevSettingGroup::Display,
        help: "Logical dpi override; reset returns to the panel's physical density.",
        choices: DENSITIES,
        read_argv: &["shell", "wm", "density"],
        write_argv: &[&["shell", "wm", "density", "{value}"]],
        default_value: "420",
        qa_value: None,
        reset_argv: Some(&["shell", "wm", "density", "reset"]),
        danger: false,
        platforms: ANDROID_PLATFORMS,
    },
    DevSettingEntry {
        key: "always_finish_activities",
        label: "Don't keep activities",
        group: DevSettingGroup::Debug,
        help: "Destroys every activity as soon as it is left (tests state restore).",
        choices: OFF_ON,
        read_argv: &[
            "shell",
            "settings",
            "get",
            "global",
            "always_finish_activities",
        ],
        write_argv: &[&[
            "shell",
            "settings",
            "put",
            "global",
            "always_finish_activities",
            "{value}",
        ]],
        default_value: "0",
        qa_value: None,
        reset_argv: None,
        danger: false,
        platforms: ANDROID_PLATFORMS,
    },
    DevSettingEntry {
        key: "anr_show_background",
        label: "Show all ANRs",
        group: DevSettingGroup::Debug,
        help: "Shows the ANR dialog for background apps too.",
        choices: OFF_ON,
        read_argv: &["shell", "settings", "get", "secure", "anr_show_background"],
        write_argv: &[&[
            "shell",
            "settings",
            "put",
            "secure",
            "anr_show_background",
            "{value}",
        ]],
        default_value: "0",
        qa_value: None,
        reset_argv: None,
        danger: false,
        platforms: ANDROID_PLATFORMS,
    },
    DevSettingEntry {
        key: "stay_on_while_plugged_in",
        label: "Stay awake",
        group: DevSettingGroup::System,
        help: "Keeps the screen on while the device is charging.",
        choices: STAY_AWAKE,
        read_argv: &[
            "shell",
            "settings",
            "get",
            "global",
            "stay_on_while_plugged_in",
        ],
        write_argv: &[&[
            "shell",
            "settings",
            "put",
            "global",
            "stay_on_while_plugged_in",
            "{value}",
        ]],
        default_value: "0",
        qa_value: Some("3"),
        reset_argv: None,
        danger: false,
        platforms: ANDROID_PLATFORMS,
    },
    DevSettingEntry {
        key: "adb_enabled",
        label: "USB debugging",
        group: DevSettingGroup::System,
        help: "Read-only on the farm: switching it off would cut this connection.",
        choices: &[],
        read_argv: &["shell", "settings", "get", "global", "adb_enabled"],
        write_argv: &[],
        default_value: "",
        qa_value: None,
        reset_argv: None,
        danger: true,
        platforms: ANDROID_PLATFORMS,
    },
];

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn catalog_keys_are_unique_and_well_formed() {
        let mut seen = HashSet::new();
        for item in CATALOG {
            assert!(seen.insert(item.key), "duplicate key {}", item.key);
            assert!(!item.key.is_empty());
            assert!(
                item.key
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "key {} must be lowercase snake_case",
                item.key
            );
            assert!(!item.label.is_empty(), "{} has no label", item.key);
            assert!(!item.help.is_empty(), "{} has no help", item.key);
            assert_eq!(entry(item.key).map(|e| e.key), Some(item.key));
        }
        assert!(entry("does_not_exist").is_none());
    }

    #[test]
    fn every_entry_has_a_read_command_and_writes_are_whitelisted() {
        for entry in CATALOG {
            assert!(
                !entry.read_argv.is_empty(),
                "{} has no read command",
                entry.key
            );
            assert_eq!(entry.read_argv[0], "shell", "{}", entry.key);
            if entry.writable() {
                assert!(
                    !entry.choices.is_empty(),
                    "{} writes without choices",
                    entry.key
                );
                assert!(entry.allows(entry.default_value), "{} default", entry.key);
            } else {
                assert!(
                    entry.choices.is_empty(),
                    "{} read-only with choices",
                    entry.key
                );
            }
        }
    }

    #[test]
    fn choices_are_unique_and_qa_values_allowed() {
        for entry in CATALOG {
            let mut values = HashSet::new();
            for choice in entry.choices {
                assert!(values.insert(choice.value), "{} duplicate value", entry.key);
                assert!(!choice.label.is_empty(), "{} empty label", entry.key);
                assert!(
                    !choice.value.contains(char::is_whitespace),
                    "{} value must not contain whitespace",
                    entry.key
                );
            }
            if let Some(qa) = entry.qa_value {
                assert!(entry.writable(), "{} read-only in QA preset", entry.key);
                assert!(entry.allows(qa), "{} QA value not allowed", entry.key);
            }
        }
        // The QA preset is exactly animations off + taps visible + stay awake.
        let qa: Vec<&str> = CATALOG
            .iter()
            .filter(|entry| entry.qa_value.is_some())
            .map(|entry| entry.key)
            .collect();
        assert_eq!(
            qa,
            [
                "show_touches",
                "window_animation_scale",
                "transition_animation_scale",
                "animator_duration_scale",
                "stay_on_while_plugged_in"
            ]
        );
    }

    #[test]
    fn value_placeholder_is_never_a_command_or_option() {
        for entry in CATALOG {
            let mut with_value = 0;
            for command in entry.write_argv {
                assert_eq!(command[0], "shell", "{}", entry.key);
                assert!(command.len() > 2, "{} command too short", entry.key);
                let mut seen = false;
                for (index, arg) in command.iter().enumerate() {
                    if arg.contains("{value}") {
                        assert_eq!(
                            *arg, "{value}",
                            "{} placeholder must be whole arg",
                            entry.key
                        );
                        assert!(index >= 2, "{} placeholder in command position", entry.key);
                        assert!(!seen, "{} placeholder twice in one command", entry.key);
                        seen = true;
                    } else {
                        assert!(!arg.contains('{'), "{} unknown placeholder", entry.key);
                    }
                }
                if seen {
                    with_value += 1;
                }
            }
            if entry.writable() {
                assert_eq!(
                    with_value, 1,
                    "{} needs exactly one value command",
                    entry.key
                );
            }
            if let Some(reset) = entry.reset_argv {
                assert_eq!(reset[0], "shell", "{}", entry.key);
                assert!(
                    !reset.iter().any(|arg| arg.contains("{value}")),
                    "{} reset must be concrete",
                    entry.key
                );
            }
        }
    }

    #[test]
    fn canonical_value_normalizes_android_number_strings() {
        let animations = entry("window_animation_scale").unwrap();
        assert_eq!(canonical_value(animations, "1.0").as_deref(), Some("1"));
        assert_eq!(canonical_value(animations, "0.5").as_deref(), Some("0.5"));
        assert_eq!(canonical_value(animations, " 2 ").as_deref(), Some("2"));
        // A value outside the catalog is kept raw for display.
        assert_eq!(canonical_value(animations, "10.0").as_deref(), Some("10.0"));
        assert_eq!(canonical_value(animations, "null"), None);
        assert_eq!(canonical_value(animations, "  "), None);

        let touches = entry("show_touches").unwrap();
        assert_eq!(canonical_value(touches, "1").as_deref(), Some("1"));
        assert_eq!(canonical_value(touches, "0.0").as_deref(), Some("0"));
    }

    #[test]
    fn catalog_for_filters_by_platform() {
        assert_eq!(catalog_for(Platform::Android).count(), CATALOG.len());
        assert_eq!(
            catalog_for(Platform::EmulatorAndroid).count(),
            CATALOG.len()
        );
        assert_eq!(catalog_for(Platform::Ios).count(), 0);
        assert_eq!(catalog_for(Platform::EmulatorIos).count(), 0);
    }
}
