use std::{
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[test]
fn managed_agent_exits_when_its_parent_pipe_closes() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_device-farm-agent"))
        .args([
            "--server",
            "http://127.0.0.1:1",
            "--fake-video",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../farm-wall/tests/fixtures/sample.h264"
            ),
        ])
        .env("LDF_MANAGED_STDIN", "1")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(child.try_wait().unwrap().is_none());
    drop(child.stdin.take());
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success());
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!("USB agent outlived its parent");
}
