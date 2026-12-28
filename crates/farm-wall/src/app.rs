//! Process entry points: environment parsing and the Rune app spec.

use super::*;

pub fn run() {
    let base = std::env::var("FARM_WALL_SERVER").ok();
    run_with_base(base);
}

/// Runs the wall against `base` (`None` keeps the default
/// `http://127.0.0.1:8080`). Environment relay targets still apply, so an
/// embedding app only overrides the server address.
pub fn run_with_base(base: Option<String>) {
    run_with_base_and_token(base, None);
}

/// Runs the wall against `base`, authenticating loopback requests to `base`
/// with an optional per-launch `local_token` (never sent to remote LAN peers).
pub fn run_with_base_and_token(base: Option<String>, local_token: Option<String>) {
    let base = base.unwrap_or_else(|| DEFAULT_SERVER.to_string());
    crate::auth::configure_local_server(&base, local_token);
    let env_targets: Vec<RelayTarget> = match RelayTarget::from_env() {
        Ok(target) => target.into_iter().collect(),
        Err(err) => {
            eprintln!("farm-wall: {err}");
            std::process::exit(2);
        }
    };
    let relays: BTreeMap<String, RelayTile> = env_targets
        .iter()
        .map(|target| (target.device_id.clone(), RelayTile::from_target(target)))
        .collect();
    // Remember the last pairing (relay URL and device id) so the next launch
    // needs no URL at all; an env relay still wins over a stale saved one.
    let prefs = rune::prefs::Prefs::open(APP_ID);
    let clean_saved_relay = |opt: Option<String>| {
        opt.filter(|u| {
            let trimmed = u.trim();
            !trimmed.is_empty()
                && !device_farm_p2p::is_serverless_p2p_url(trimmed)
                && !trimmed.contains("127.0.0.1")
                && !trimmed.contains("localhost")
        })
    };
    let saved_url: Option<String> = clean_saved_relay(prefs.get("relay_url"));
    let saved_share_url: Option<String> = clean_saved_relay(prefs.get("share_relay_url"));
    let saved_device: Option<String> = prefs.get("relay_device");
    // Say where prefilled values came from instead of presenting them as
    // something the operator typed in this session.
    let prefilled = env_targets.is_empty() && (saved_url.is_some() || saved_device.is_some());
    let mut pairing = PairingForm::with_relay_url(
        env_targets
            .first()
            .map(|target| target.relay_url.clone())
            .or(saved_url)
            .unwrap_or_default(),
    );
    pairing.prefilled = prefilled;
    // An environment target already chose the device; a stale saved id would
    // silently mix two pairings.
    if env_targets.is_empty()
        && let Some(device) = saved_device
    {
        pairing.device_id = TextEdit::new(device);
    }
    let feed = DeviceFeed::default();
    let previews = PreviewHub::default();
    let readiness_client = ReadinessClient::default();
    let spec = AppSpec::<State> {
        setup: Some(|s: &mut State, waker| {
            s.feed.set_waker(waker.clone());
            s.previews.set_waker(waker.clone());
            s.remote_share.set_waker(waker.clone());
            s.readiness_client.set_waker(waker.clone());
            s.actions.set_waker(waker);
        }),
        poll: Some(poll),
        on_key: Some(handle_key),
        scenes: &[
            ("demo", scene_demo),
            ("focus", scene_focus),
            ("capture_error", scene_capture_error),
            ("preparing_display", scene_preparing_display),
            ("first_run", scene_first_run),
            ("report", scene_report),
            ("worst_meta", scene_worst_meta),
            ("worst_tile", scene_worst_tile),
            ("worst_dev", scene_worst_dev),
            ("worst_pair", scene_worst_pair),
            ("worst_empty", scene_worst_empty),
            ("worst_many", scene_worst_many),
        ],
        min_size: Some((680.0, 520.0)),
        fonts: opencode::FONTS,
        families: (opencode::SANS, opencode::MONO),
        ..AppSpec::new(
            "OpenDevice",
            (1280.0, 800.0),
            || unreachable!("init is overridden"),
            view,
        )
    };
    let ready_feed = feed.clone();
    let ready_previews = previews.clone();
    let ready_readiness = readiness_client.clone();
    let ready_base = base.clone();
    let ready_targets = env_targets.clone();
    let headless_flag = std::env::args()
        .skip(1)
        .any(|arg| matches!(arg.as_str(), "--snap" | "--scene" | "--tree"));
    let mut app = App::new(spec).tab_visits_controls(true);
    if !headless_flag {
        app = app.maximized(true);
    }
    app.init(move || {
        let mut state = State::new(
            feed.clone(),
            previews.clone(),
            base.clone(),
            relays,
            pairing,
        );
        state.readiness_client = readiness_client.clone();
        if let Some(url) = saved_share_url.clone().filter(|v| !v.trim().is_empty()) {
            state.share_form.relay_url = TextEdit::new(url);
        } else if !state.pairing.relay_url.text.trim().is_empty() {
            state.share_form.relay_url = TextEdit::new(state.pairing.relay_url.text.clone());
        }
        state.prefs = Some(prefs);
        state
    })
    .on_ready(move |_window| {
        // Network startup is deferred until after the first frame.
        // Mainline DHT is initialized lazily only when the user explicitly
        // starts or joins a Direct P2P remote share.
        ready_readiness.probe();
        ready_feed.discovery().start(discovery::port_from_env());
        ready_feed.start(ready_base.clone());
        ready_previews.start();
        for target in &ready_targets {
            ready_previews.start_relay(target.clone());
        }
    })
    .run();
}
