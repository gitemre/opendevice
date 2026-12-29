//! S0/S1: the wall renders headlessly to a PNG and an element tree, so CI can
//! check it without a display.

#[test]
fn headless_snapshot_renders_the_demo_wall() {
    let png = std::env::temp_dir().join(format!("farm-wall-{}.png", std::process::id()));
    let tree = std::env::temp_dir().join(format!("farm-wall-{}.json", std::process::id()));
    let status = std::process::Command::new(env!("CARGO_BIN_EXE_farm-wall"))
        .args([
            "--snap",
            png.to_str().expect("utf-8 temp path"),
            "--tree",
            tree.to_str().expect("utf-8 temp path"),
            "--scene",
            "demo",
            "--size",
            "1280x800",
        ])
        .status()
        .expect("run farm-wall");
    assert!(status.success(), "farm-wall exited with {status}");

    let png_bytes = std::fs::read(&png).expect("snapshot written");
    assert!(png_bytes.starts_with(b"\x89PNG"), "snapshot is a PNG");

    let tree_json = std::fs::read_to_string(&tree).expect("tree written");
    for name in [
        "Pixel 8",
        "iPhone 12",
        "Android emulator",
        "Relay · relaydemo234567a",
    ] {
        assert!(tree_json.contains(name), "tree lists {name}");
    }
    for key in [
        "Device Overview",
        "overview-pixel-8",
        "favorite-pixel-8",
        "overview-list",
    ] {
        assert!(tree_json.contains(key), "overview missing {key}");
    }
    // The hub sidebar lists all devices; pairing is one toolbar action and the
    // dialog stays closed until asked for.
    assert!(tree_json.contains("Search"), "sidebar has instant search");
    assert!(
        tree_json.contains("This Computer"),
        "sidebar groups local devices"
    );
    assert!(
        !tree_json.contains("Relay URL"),
        "the pairing dialog is closed by default"
    );
    assert!(
        tree_json.contains("Open Pixel 8"),
        "a sidebar row selects the device on the stage"
    );

    let _ = std::fs::remove_file(&png);
    let _ = std::fs::remove_file(&tree);
}

#[test]
fn headless_snapshot_renders_one_focused_tile() {
    let png = std::env::temp_dir().join(format!("farm-wall-focus-{}.png", std::process::id()));
    let tree = std::env::temp_dir().join(format!("farm-wall-focus-{}.json", std::process::id()));
    let status = std::process::Command::new(env!("CARGO_BIN_EXE_farm-wall"))
        .args([
            "--snap",
            png.to_str().expect("utf-8 temp path"),
            "--tree",
            tree.to_str().expect("utf-8 temp path"),
            "--scene",
            "focus",
            "--size",
            "1280x800",
        ])
        .status()
        .expect("run farm-wall");
    assert!(status.success(), "farm-wall exited with {status}");

    let png_bytes = std::fs::read(&png).expect("snapshot written");
    assert!(png_bytes.starts_with(b"\x89PNG"), "snapshot is a PNG");

    let tree_json = std::fs::read_to_string(&tree).expect("tree written");
    // The selected device fills the center stage with hardware dock & inspector...
    assert!(tree_json.contains("Pixel 8"), "the focused device is shown");
    assert!(
        tree_json.contains("Live"),
        "control status badge shows live state"
    );
    for label in [
        "Home",
        "Apps",
        "toggle-keyboard-bar",
        "advanced-details",
        "Share on LAN",
    ] {
        assert!(tree_json.contains(label), "the studio surface has {label}");
    }
    // ...and the other devices stay visible in the left sidebar.
    assert!(
        tree_json.contains("iPhone 12"),
        "other devices remain selectable in the sidebar"
    );

    let _ = std::fs::remove_file(&png);
    let _ = std::fs::remove_file(&tree);
}

/// Worst-case fixtures must stay inside their cards at the smallest supported
/// window; the element tree lists every overflowing element.
#[test]
fn worst_case_scenes_do_not_overflow() {
    for scene in [
        "capture_error",
        "preparing_display",
        "advanced",
        "worst_meta",
        "worst_tile",
        "worst_dev",
        "worst_pair",
        "worst_empty",
        "worst_many",
    ] {
        let png =
            std::env::temp_dir().join(format!("farm-wall-{scene}-{}.png", std::process::id()));
        let tree =
            std::env::temp_dir().join(format!("farm-wall-{scene}-{}.json", std::process::id()));
        let status = std::process::Command::new(env!("CARGO_BIN_EXE_farm-wall"))
            .args([
                "--snap",
                png.to_str().expect("utf-8 temp path"),
                "--tree",
                tree.to_str().expect("utf-8 temp path"),
                "--scene",
                scene,
                "--size",
                "900x600",
            ])
            .status()
            .expect("run farm-wall");
        assert!(status.success(), "{scene}: farm-wall exited with {status}");
        let tree_json = std::fs::read_to_string(&tree).expect("tree written");
        let value: serde_json::Value = serde_json::from_str(&tree_json).expect("tree is JSON");
        let warnings = value
            .get("warnings")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        assert!(
            warnings.is_empty(),
            "{scene} overflows at 900x600: {warnings:?}"
        );
        if scene == "advanced" {
            for reading in ["59.9 fps", "3.25 Mbps", "4.2 ms"] {
                assert!(
                    tree_json.contains(reading),
                    "missing stream reading {reading}"
                );
            }
        }
        if scene == "preparing_display" {
            assert!(tree_json.contains("Preparing iPhone"));
            assert!(tree_json.contains("Developer Disk Image"));
            assert!(!tree_json.contains("retry-capture-iphone-12"));
        }
        if scene == "capture_error" {
            for label in [
                "Developer Disk Image",
                "Retrying automatically",
                "retry-capture-iphone-12",
            ] {
                assert!(
                    tree_json.contains(label),
                    "capture error UI missing {label}"
                );
            }
        }
        if scene == "worst_dev" {
            for label in ["Show taps", "TOUCH", "Reset to Defaults", "device offline"] {
                assert!(tree_json.contains(label), "the Dev pane has {label}");
            }
        }
        if scene == "worst_pair" {
            assert!(tree_json.contains("Relay URL"), "the pairing form is open");
            assert!(tree_json.contains("Connect"));
            assert!(
                tree_json.contains("\"secure\": true"),
                "the pairing code stays masked"
            );
            assert!(
                !tree_json.contains("AAAABBBBCCCCDDDD"),
                "the pairing code never reaches the tree"
            );
        }
        let _ = std::fs::remove_file(&png);
        let _ = std::fs::remove_file(&tree);
    }

    // Exercise both OpenCode appearances at compact width.
    for theme in ["dark", "light"] {
        for scene in [
            "focus",
            "list",
            "drawer",
            "commands",
            "more",
            "typing",
            "single",
            "logs",
            "share",
            "report",
            "remote",
            "first_run",
            "worst_pair",
            "worst_dev",
            "capture_error",
            "preparing_display",
        ] {
            let png = std::env::temp_dir().join(format!(
                "farm-wall-compact-{scene}-{}.png",
                std::process::id()
            ));
            let tree = std::env::temp_dir().join(format!(
                "farm-wall-compact-{scene}-{}.json",
                std::process::id()
            ));
            let status = std::process::Command::new(env!("CARGO_BIN_EXE_farm-wall"))
                .args([
                    "--snap",
                    png.to_str().expect("utf-8 temp path"),
                    "--tree",
                    tree.to_str().expect("utf-8 temp path"),
                    "--scene",
                    scene,
                    "--size",
                    "720x540",
                    "--theme",
                    theme,
                ])
                .status()
                .expect("run farm-wall");
            assert!(status.success(), "compact {scene}: exited with {status}");
            let tree_json = std::fs::read_to_string(&tree).expect("tree written");
            let value: serde_json::Value = serde_json::from_str(&tree_json).expect("tree is JSON");
            assert_eq!(value["dark_system"], theme == "dark");
            if scene == "typing" {
                assert!(tree_json.contains("send-pixel-8"));
            }
            let warnings = value
                .get("warnings")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default();
            assert!(
                warnings.is_empty(),
                "compact {scene} ({theme}) overflows at 720x540: {warnings:?}"
            );
            let _ = std::fs::remove_file(&png);
            let _ = std::fs::remove_file(&tree);
        }
    }
}
