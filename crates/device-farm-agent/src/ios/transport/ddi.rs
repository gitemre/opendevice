//! iOS 27 developer image preparation on the existing USB tunnel.

mod assets;
mod sign;

use super::*;
use idevice::services::mobile_image_mounter::ImageMounter;

type Client = CryptexdClient<Box<dyn ReadWrite>>;
pub(super) const IDENTIFIER: &str = "com.apple.MobileAsset.DDI";

async fn mounter(core: &CoreDevice) -> Result<ImageMounter, IdeviceError> {
    let mounter = ImageMounter::connect(&core.provider).await?;
    // Re-query lockdown after connecting to mobile_image_mounter.
    let mut lockdown = LockdownClient::connect(&core.provider).await?;
    lockdown.get_value(Some("ProductVersion"), None).await?;
    Ok(mounter)
}

async fn mounter_state(core: &CoreDevice) -> Result<(bool, bool), IdeviceError> {
    let mut mounter = mounter(core).await?;
    let developer_mode = mounter.query_developer_mode_status().await?;
    let mounted = mounter.copy_devices().await?.iter().any(|entry| {
        entry
            .as_dictionary()
            .and_then(|d| d.get("DiskImageType"))
            .and_then(plist::Value::as_string)
            == Some("Personalized")
    });
    Ok((developer_mode, mounted))
}

async fn client(stack: &mut RsdStack) -> Result<Client, IdeviceError> {
    let name = Client::rsd_service_name();
    let port = stack
        .handshake
        .services
        .get(name.as_ref())
        .ok_or(IdeviceError::ServiceNotFound)?
        .port;
    let stream = stack.handle.connect_to_service_port(port).await?;
    Client::new(stream).await
}

const RETRY: &str = "Could not prepare the Developer Disk Image. Unlock the iPhone, confirm Trust and check the USB connection.";
const CONFLICT: &str = "The current Developer Disk Image is not providing video. Restart the iPhone, unlock it and retry.";

fn failure<E: std::fmt::Display>(reason: &'static str) -> impl FnOnce(E) -> AgentError {
    move |error| {
        tracing::warn!(%error, "iOS developer image preparation failed");
        AgentError::IosDdi(reason)
    }
}

async fn installed(stack: &mut RsdStack) -> Result<Option<String>, IdeviceError> {
    Ok(client(stack)
        .await?
        .copy_installed()
        .await?
        .into_iter()
        .find(|image| image.identifier == IDENTIFIER)
        .map(|image| image.version))
}

#[derive(Debug, PartialEq)]
enum Action {
    Install,
    RemoveLegacyMount,
    Replace(String),
}

fn action(current: Option<String>, mounted: bool) -> Result<Action, AgentError> {
    match current {
        None if mounted => Ok(Action::RemoveLegacyMount),
        None => Ok(Action::Install),
        Some(version)
            if super::super::parse_ios_major(&version).is_some_and(|v| v < 27)
                || (version == assets::VERSION && !mounted) =>
        {
            Ok(Action::Replace(version))
        }
        // Never downgrade a newer image or remove a mounted current image.
        Some(_) => Err(AgentError::IosDdi(CONFLICT)),
    }
}

async fn prepare(
    core: Arc<CoreDevice>,
    viewer: &tokio::sync::oneshot::Sender<()>,
) -> Result<(), AgentError> {
    // Serialize per phone. Do not cache this handshake: displayservice is
    // published on a new tunnel after installation, sometimes after a delay.
    let mut guard = core.rsd.lock().await;
    if viewer.is_closed() {
        return Ok(());
    }
    *guard = None;
    let mut slot = None;
    let stack = core.ensure_rsd(&mut slot).await?;
    if stack.handshake.services.contains_key(DISPLAY_SERVICE) {
        return Ok(());
    }
    let (enabled, mounted) = mounter_state(&core).await.map_err(failure(RETRY))?;
    if !enabled {
        return Err(AgentError::IosDdi(
            "Enable Developer Mode in Settings > Privacy & Security, then unlock the iPhone.",
        ));
    }
    let features = stack
        .handshake
        .services
        .get(Client::rsd_service_name().as_ref())
        .and_then(|s| s.features.as_ref());
    if !features.is_some_and(|f| {
        ["CryptexInstall", "ReadIdentifiers"]
            .iter()
            .all(|k| f.iter().any(|v| v == k))
    }) {
        return Err(AgentError::IosDdi(
            "This device does not advertise automatic Developer Disk Image installation.",
        ));
    }
    let plan = action(installed(stack).await.map_err(failure(RETRY))?, mounted)?;
    tracing::info!(
        version = assets::VERSION,
        "preparing iOS Developer Disk Image"
    );
    let image = assets::obtain().await.map_err(failure(
        "Could not download or verify the Developer Disk Image. Check internet access to GitHub and retry."))?;
    if viewer.is_closed() {
        return Ok(());
    }
    let request = sign::personalize(stack, image).await.map_err(failure(
        "Could not personalize the Developer Disk Image. Keep the phone unlocked and check the connection to Apple."))?;

    // Recheck after the network round trips, before changing the phone.
    let mut fresh = None;
    let stack = core.ensure_rsd(&mut fresh).await?;
    if stack.handshake.services.contains_key(DISPLAY_SERVICE) {
        return Ok(());
    }
    let (enabled, mounted) = mounter_state(&core).await.map_err(failure(RETRY))?;
    if !enabled || action(installed(stack).await.map_err(failure(RETRY))?, mounted)? != plan {
        return Err(AgentError::IosDdi(RETRY));
    }
    // The viewer may have disconnected while we were downloading or
    // signing. From this point on, finish any replacement as one operation.
    if viewer.is_closed() {
        return Ok(());
    }
    match plan {
        Action::Install => {}
        Action::RemoveLegacyMount => {
            mounter(&core)
                .await
                .map_err(failure(RETRY))?
                .unmount_image("/System/Developer")
                .await
                .map_err(failure(CONFLICT))?;
        }
        Action::Replace(version) => {
            client(stack)
                .await
                .map_err(failure(RETRY))?
                .uninstall(IDENTIFIER, Some(&version))
                .await
                .map_err(failure(CONFLICT))?;
        }
    }
    client(stack)
        .await
        .map_err(failure(RETRY))?
        .install(request)
        .await
        .map_err(failure(
            "iOS did not accept the Developer Disk Image. Unlock the phone and retry.",
        ))?;
    tracing::info!(
        version = assets::VERSION,
        "iOS accepted the Developer Disk Image"
    );
    Ok(())
}

pub(super) async fn ensure(core: Arc<CoreDevice>) -> Result<(), AgentError> {
    let (viewer, _connected) = tokio::sync::oneshot::channel();
    // Finish an in-flight transfer even if its viewer disconnects.
    tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(150), prepare(core, &viewer))
            .await
            .map_err(|_| {
                AgentError::IosDdi(
                    "Developer Disk Image setup timed out. Check USB and internet access.",
                )
            })?
    })
    .await
    .map_err(failure(RETRY))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_replace_legacy_or_stale_images_when_display_is_missing() {
        assert_eq!(action(None, false).unwrap(), Action::Install);
        assert_eq!(action(None, true).unwrap(), Action::RemoveLegacyMount);
        assert_eq!(
            action(Some("26.6.0".into()), true).unwrap(),
            Action::Replace("26.6.0".into())
        );
        assert_eq!(
            action(Some(assets::VERSION.into()), false).unwrap(),
            Action::Replace(assets::VERSION.into())
        );
        for version in [assets::VERSION, "28.1.1", "unknown"] {
            assert!(action(Some(version.into()), true).is_err());
        }
    }

    async fn phone() -> UsbmuxdTransport {
        let source = UsbmuxdSource::new(None, "OpenDevice DDI test").unwrap();
        let mut conn = source.addr.connect(0).await.unwrap();
        let phones: Vec<_> = conn
            .get_devices()
            .await
            .unwrap()
            .into_iter()
            .filter(|d| matches!(d.connection_type, Connection::Usb))
            .collect();
        assert_eq!(phones.len(), 1, "connect exactly one USB test device");
        UsbmuxdTransport::new(&phones[0], source.addr, source.label)
    }

    #[tokio::test]
    #[ignore = "requires one trusted iOS 27+ USB device, read-only"]
    async fn usb_ddi_status() {
        let phone = phone().await;
        let core = &phone.core;
        let state = bounded("query image mounter", mounter_state(core))
            .await
            .unwrap();
        eprintln!("Developer Mode {}, personalized mount {}", state.0, state.1);
        let mut slot = None;
        let stack = core.ensure_rsd(&mut slot).await.unwrap();
        eprintln!(
            "display {}, deviceinfo {}, cryptexd features {:?}",
            stack.handshake.services.contains_key(DISPLAY_SERVICE),
            stack.handshake.services.contains_key(DEVICE_INFO_SERVICE),
            stack
                .handshake
                .services
                .get(Client::rsd_service_name().as_ref())
                .map(|s| &s.features)
        );
        let list = bounded("list installed images", async {
            client(stack).await?.copy_installed().await
        })
        .await
        .unwrap();
        eprintln!(
            "DDI {:?}",
            list.iter()
                .find(|c| c.identifier == IDENTIFIER)
                .map(|c| &c.version)
        );
    }

    #[tokio::test]
    #[ignore = "requires HTTPS and one trusted iOS 27 USB device, no installation"]
    async fn usb_ddi_preflight() {
        let phone = phone().await;
        let image = assets::obtain().await.unwrap();
        eprintln!("Verified image {}", assets::VERSION);
        let core = &phone.core;
        let mut slot = None;
        let stack = core.ensure_rsd(&mut slot).await.unwrap();
        let signed = tokio::time::timeout(Duration::from_secs(60), sign::personalize(stack, image))
            .await
            .unwrap()
            .unwrap();
        assert!(!signed.im4m.is_empty());
        eprintln!("Received personalized Apple ticket");
    }

    #[tokio::test]
    #[ignore = "real iPhone. May install DDI and open screen capture. Never stores frames"]
    async fn usb_auto_display() {
        use crate::{DeviceBackend, ios::IosBackend};
        use device_farm_protocol::{ControlMsg, Frame};

        let phone = Arc::new(phone().await);
        let info = phone.device_info().await.unwrap();
        assert_eq!(
            info.os_version
                .as_deref()
                .and_then(crate::ios::parse_ios_major),
            Some(27)
        );
        // Destructive setup is opt-in even when running ignored tests.
        let reinstall = std::env::var("OD_TEST_REINSTALL_DDI").as_deref() == Ok("1");
        if reinstall {
            let image = assets::obtain().await.unwrap();
            let mut slot = None;
            let stack = phone.core.ensure_rsd(&mut slot).await.unwrap();
            assert_eq!(
                installed(stack).await.unwrap().as_deref(),
                Some(assets::VERSION)
            );
            assert!(stack.handshake.services.contains_key(DISPLAY_SERVICE));
            sign::personalize(stack, image)
                .await
                .expect("verify signing before removal");
            client(stack)
                .await
                .unwrap()
                .uninstall(IDENTIFIER, Some(assets::VERSION))
                .await
                .unwrap();
            eprintln!("Removed test DDI");
            drop(slot);
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        let mut slot = None;
        let stack = phone.core.ensure_rsd(&mut slot).await.unwrap();
        let before = installed(stack).await.unwrap();
        let display = stack.handshake.services.contains_key(DISPLAY_SERVICE);
        eprintln!("Before session: DDI {before:?}, display {display}");
        drop(slot);
        let backend = IosBackend::from_info(phone.clone(), info);
        let mut session = backend.start_session("test-device", "test-session");
        let started = Instant::now();
        let mut setups = 0;
        let video = tokio::time::timeout(Duration::from_secs(170), async {
            while let Some(frame) = session.outbound.recv().await {
                if matches!(frame, Frame::VideoNal(_)) {
                    eprintln!("Video arrived after {:?}", started.elapsed());
                    return true;
                }
                match frame.decode_control() {
                    Some(ControlMsg::PreparingDisplay) => {
                        setups += 1;
                        eprintln!("Automatic preparation started");
                    }
                    Some(ControlMsg::CaptureUnavailable { message }) => {
                        eprintln!("Capture: {message}");
                        return false;
                    }
                    _ => {}
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        let _ = session.cancel.send(());
        tokio::time::sleep(Duration::from_millis(800)).await;
        let mut slot = None;
        let stack = phone.core.ensure_rsd(&mut slot).await.unwrap();
        let after = installed(stack).await.unwrap();
        let ready = stack.handshake.services.contains_key(DISPLAY_SERVICE);
        eprintln!("After session: DDI {after:?}, display {ready}");
        assert!(ready && video);
        assert_eq!(setups, u32::from(!display));
        if reinstall {
            assert!(before.is_none() && !display);
            assert_eq!(after.as_deref(), Some(assets::VERSION));
        }
    }
}
