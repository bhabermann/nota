use super::*;
use std::sync::atomic::AtomicUsize;
use tauri::Listener;

// The Rust test executable needs the same Common Controls activation context as
// Nota's desktop executable when it initializes the Wry runtime.
#[cfg(target_env = "msvc")]
#[used]
#[unsafe(link_section = ".drectve")]
static COMMON_CONTROLS_MANIFEST: [u8; 168] = *br#" /MANIFESTDEPENDENCY:"type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'" "#;

#[test]
fn meters_preserve_short_peaks_independently() {
    for (system_burst, microphone_burst) in [(0.2, 0.0), (0.0, 0.3)] {
        let mut system = MeterPeak::default();
        let mut microphone = MeterPeak::default();
        system.observe(system_burst);
        microphone.observe(microphone_burst);
        for _ in 0..9 {
            system.observe(0.0);
            microphone.observe(0.0);
        }
        assert_eq!(
            (system.take(), microphone.take()),
            (system_burst, microphone_burst)
        );
        assert_eq!((system.take(), microphone.take()), (0.0, 0.0));
    }
}

#[test]
fn meter_rejects_invalid_values_and_clears_after_take() {
    let mut peak = MeterPeak::default();
    peak.observe(0.4);
    peak.observe(f32::NAN);
    peak.observe(f32::INFINITY);
    assert_eq!(peak.take(), 0.4);
    peak.observe(-0.1);
    assert_eq!(peak.take(), 0.0);
    peak.observe(2.0);
    assert_eq!(peak.take(), 1.0);
}

#[test]
fn concurrent_window_and_tray_stop_finalize_once() {
    const FIXTURE_ROOT: &str = "NOTA_CONCURRENT_STOP_TEST_ROOT";
    let Some(root) = std::env::var_os(FIXTURE_ROOT).map(PathBuf::from) else {
        // The Tauri runtime can retain managed SQLite handles until process exit.
        let root = std::env::temp_dir().join(format!("nota-stop-test-{}", Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "controller::capture_regression_tests::concurrent_window_and_tray_stop_finalize_once",
                "--nocapture",
            ])
            .env(FIXTURE_ROOT, &root)
            .output()
            .unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert!(
            child.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr)
        );
        return;
    };
    let paths = AppPaths {
        recovery: root.clone(),
        logs: root.clone(),
        default_recordings: root.clone(),
        default_ai_documents: root.clone(),
        legacy_default_recordings: root.clone(),
        database: root.join("nota.db"),
    };
    let storage = Arc::new(Storage::open(paths.clone()).unwrap());
    let recorder = Arc::new(RecordingController::new(Arc::clone(&storage)));
    let mut context = tauri::generate_context!();
    context.config_mut().app.windows.clear();
    let app = tauri::Builder::default()
        .any_thread()
        .manage(AppState {
            storage: Arc::clone(&storage),
            recorder: Arc::clone(&recorder),
            asr: Arc::new(AsrManager::new(Arc::clone(&storage), Arc::new(|| false))),
            ai: Arc::new(AiManager::new(Arc::clone(&storage))),
            importer: Arc::new(
                AudioImportManager::new(Arc::clone(&storage), Arc::new(|| false)).unwrap(),
            ),
            voiceprints: Arc::new(VoiceprintManager::new(Arc::clone(&storage)).unwrap()),
            media_start_gate: Mutex::new(()),
            tray_state: Mutex::new(None),
        })
        .build(context)
        .unwrap();

    let completed = Arc::new(AtomicUsize::new(0));
    let completed_events = Arc::clone(&completed);
    app.listen("recording://snapshot", move |event| {
        let snapshot: RecordingSnapshot = serde_json::from_str(event.payload()).unwrap();
        if snapshot.state == RecordingState::Completed {
            completed_events.fetch_add(1, Ordering::Relaxed);
        }
    });

    let session_id = Uuid::new_v4().to_string();
    let partial = root.join("synthetic.ogg.partial");
    let output = root.join("synthetic.ogg");
    let mut writer = OpusOggWriter::create(&partial).unwrap();
    let frame: Vec<f32> = (0..480)
        .map(|sample| (sample as f32 * std::f32::consts::TAU / 48.0).sin() * 0.25)
        .collect();
    for _ in 0..20 {
        writer.push_frame(&frame).unwrap();
    }

    let (release, held) = crossbeam_channel::bounded(0);
    let (system_sender, system_rx) = unbounded();
    let (microphone_sender, microphone_rx) = unbounded();
    let capture_selection = CaptureSelection::Process {
        target_id: "synthetic".into(),
    };
    let mut runtime = RecordingRuntime {
        session_id: session_id.clone(),
        stop: Arc::new(AtomicBool::new(false)),
        paused: Arc::new(AtomicBool::new(false)),
        system_capture: None,
        microphone_capture: None,
        system_sender,
        microphone_sender,
        system_health: Arc::new(Mutex::new(Arc::new(AtomicBool::new(true)))),
        microphone_health: Arc::new(Mutex::new(Arc::new(AtomicBool::new(false)))),
        microphone_enabled: Arc::new(AtomicBool::new(false)),
        microphone_source_epoch: Arc::new(AtomicU64::new(0)),
        capture_selection: capture_selection.clone(),
        aec_mode: AecMode::Off,
        auto_should_enable_aec: false,
        worker: None,
        process_event_monitor: None,
    };
    let request = StartRecordingRequest {
        capture: capture_selection,
        microphone: None,
        aec_mode: AecMode::Off,
        output_directory: root.to_string_lossy().into_owned(),
    };
    runtime.worker = Some({
        let app = app.handle().clone();
        let recorder = Arc::clone(&recorder);
        let session_id = session_id.clone();
        let output = output.clone();
        let partial = partial.clone();
        let stop = Arc::clone(&runtime.stop);
        let paused = Arc::clone(&runtime.paused);
        let system_health = Arc::clone(&runtime.system_health);
        let microphone_health = Arc::clone(&runtime.microphone_health);
        let microphone_enabled = Arc::clone(&runtime.microphone_enabled);
        let microphone_source_epoch = Arc::clone(&runtime.microphone_source_epoch);
        std::thread::spawn(move || {
            held.recv_timeout(Duration::from_secs(15)).unwrap();
            recording_worker(
                app,
                recorder,
                writer,
                partial,
                output,
                session_id,
                Utc::now(),
                request,
                None,
                system_rx,
                microphone_rx,
                false,
                system_health,
                microphone_health,
                microphone_enabled,
                microphone_source_epoch,
                stop,
                paused,
            );
        })
    });
    *recorder.runtime.lock() = Some(runtime);
    {
        let mut snapshot = recorder.snapshot.lock();
        snapshot.state = RecordingState::Recording;
        snapshot.session_id = Some(session_id.clone());
        snapshot.active_duration_ms = 200;
    }

    let from_tray = stop_in_background(app.handle(), Arc::clone(&recorder));
    let from_window = tauri::async_runtime::block_on(stop_recording(
        app.handle().clone(),
        app.state::<AppState>(),
    ))
    .unwrap();
    assert_eq!(from_window.state, RecordingState::Finalizing);
    tauri::async_runtime::block_on(from_tray).unwrap();
    assert_eq!(recorder.snapshot().state, RecordingState::Finalizing);
    assert!(storage.list_recordings().unwrap().is_empty());
    release.send_timeout((), Duration::from_secs(15)).unwrap();
    recorder.wait_for_finalizer().unwrap();

    let snapshot = recorder.snapshot();
    assert_eq!(snapshot.state, RecordingState::Completed);
    assert!(snapshot.fault.is_none());
    assert_eq!(completed.load(Ordering::Relaxed), 1);
    assert_eq!(
        tray_controls(snapshot.state),
        tray_controls(RecordingState::Idle)
    );
    assert!(!partial.exists());

    let reopened = Storage::open(paths).unwrap();
    let items = reopened.list_recordings().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, session_id);
    assert_eq!(Path::new(&items[0].path), output);
    let mut packets = ogg::PacketReader::new(std::fs::File::open(&output).unwrap());
    assert!(
        packets
            .read_packet_expected()
            .unwrap()
            .data
            .starts_with(b"OpusHead")
    );
    assert!(
        packets
            .read_packet_expected()
            .unwrap()
            .data
            .starts_with(b"OpusTags")
    );
    let mut decoder = opus::Decoder::new(48_000, opus::Channels::Mono).unwrap();
    let mut pcm = [0.0; 5760];
    let mut peak = 0.0f32;
    while let Some(packet) = packets.read_packet().unwrap() {
        let decoded = decoder.decode_float(&packet.data, &mut pcm, false).unwrap();
        for sample in &pcm[..decoded] {
            peak = peak.max(sample.abs());
        }
    }
    assert!(peak > 0.1, "decoded audio must contain the synthetic tone");
}
