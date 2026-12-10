mod engine;
mod midi;
mod midi_in;
mod section_colors;
mod settings;
mod ss_mapping;

use engine::{Engine, Snapshot};
use midi::{Hub, Opener};
use settings::Settings;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, State};

const EVENT: &str = "bridge-status";
const ALREADY_RUNNING: &str = "already running";

struct App {
    settings_path: PathBuf,
    settings: Mutex<Settings>,
    engine: Mutex<Option<Engine>>,
    /// Why the last start (or the engine itself) failed; shown while stopped.
    error: Mutex<String>,
    /// Non-fatal problem shown beside the status (the settings could not be saved).
    warning: Mutex<String>,
    /// Serializes start, stop and reaping a dead engine, so a start never races a join that still holds the port.
    /// It is held across joins, so the status path never waits for it (it only `try_lock`s to reap).
    lifecycle: Mutex<()>,
    /// Section lighting (MIDI port, table): independent of the engine, which only feeds it sections.
    /// Its lock is a leaf: never hold another of these while calling into it.
    midi: Arc<Hub>,
}

fn guard<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn try_guard<T>(m: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    match m.try_lock() {
        Ok(g) => Some(g),
        Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

impl App {
    /// Loads settings and, if `auto_start` is on, starts; a failed auto-start shows up in the status.
    fn init(settings_path: PathBuf) -> App {
        Self::init_with(settings_path, Box::new(midi::open))
    }

    /// Opens the MIDI port with `open_midi` right away if section lighting is on.
    fn init_with(settings_path: PathBuf, open_midi: Opener) -> App {
        let settings = Settings::load(&settings_path);
        let app = App {
            settings_path,
            settings: Mutex::new(settings.clone()),
            engine: Mutex::new(None),
            error: Mutex::new(String::new()),
            warning: Mutex::new(String::new()),
            lifecycle: Mutex::new(()),
            midi: Arc::new(Hub::new(open_midi)),
        };
        if app.midi.apply(&settings) {
            app.midi.nudge();
        }
        if settings.auto_start {
            let _ = app.start(&settings);
        }
        app
    }

    fn snapshot(&self) -> Snapshot {
        // Reap a dead engine unless a start/stop is in progress. The join runs under `lifecycle` only, never the
        // engine mutex, so concurrent snapshots keep answering (a stopping engine already reads as stopped).
        if let Some(_l) = try_guard(&self.lifecycle) {
            self.reap();
        }
        let mut snap = match guard(&self.engine).as_ref() {
            Some(e) => e.snapshot(),
            None => Snapshot::stopped(guard(&self.error).clone()),
        };
        snap.midi_log = self.midi.log();
        snap.lighting_paused = self.midi.paused();
        snap.lighting_skipped = self.midi.skipped();
        let (midi, save) = (self.midi.warning(), guard(&self.warning).clone());
        snap.warning = [snap.warning.as_str(), &midi]
            .into_iter()
            .filter(|w| !w.is_empty())
            .collect::<Vec<_>>()
            .join("; ");
        snap.save_warning = save;
        snap
    }

    /// Takes a failed engine out (engine mutex only briefly) and joins it. The caller holds `lifecycle`.
    fn reap(&self) {
        let dead = {
            let mut eng = guard(&self.engine);
            if eng.as_ref().is_some_and(Engine::failed) {
                eng.take()
            } else {
                None
            }
        };
        if let Some(e) = dead {
            *guard(&self.error) = e
                .stop()
                .unwrap_or_else(|| "the bridge stopped unexpectedly".into());
        }
    }

    fn save_settings(&self, mut s: Settings) -> Result<(), String> {
        // Lifecycle first (as in start), so a concurrent start cannot seed the engine from older settings.
        let _l = guard(&self.lifecycle);
        s.normalize();
        s.validate()?;
        s.save(&self.settings_path)?;
        *guard(&self.settings) = s.clone();
        guard(&self.warning).clear();
        if self.midi.apply(&s) {
            self.midi.nudge(); // live, running or not
        }
        if let Some(e) = guard(&self.engine).as_ref() {
            e.set_offset(s.light_offset_ms);
        }
        Ok(())
    }

    /// Pauses or resumes automatic MIDI lighting: applied at once, then persisted (a failed save is returned but the
    /// pause still holds until quit).
    fn set_lighting_paused(&self, paused: bool) -> Result<(), String> {
        let mut s = guard(&self.settings);
        s.lighting_paused = paused;
        self.midi.set_paused(paused);
        s.save(&self.settings_path)
    }

    /// Flips the pause (the global hotkey's action); same path as the buttons, so status and settings follow.
    fn toggle_lighting_paused(&self) -> Result<(), String> {
        self.set_lighting_paused(!self.midi.paused())
    }

    /// Starts and then saves `s`. Already running is refused first, before anything is validated or saved.
    fn start(&self, s: &Settings) -> Result<(), String> {
        let mut s = s.clone();
        s.normalize();
        let s = &s;
        let _l = guard(&self.lifecycle);
        self.reap(); // Start works right after a crash
        if guard(&self.engine).is_some() {
            return Err(ALREADY_RUNNING.into());
        }
        let r = s
            .validate()
            .and_then(|_| Engine::start(s, self.midi.clone()));
        let engine = match r {
            Ok(e) => e,
            Err(msg) => {
                *guard(&self.error) = msg.clone();
                return Err(msg);
            }
        };
        let gated = engine.gated();
        *guard(&self.engine) = Some(engine);
        guard(&self.error).clear();
        // The bridge is running with `s`; a failed save is a warning, not a failed start.
        *guard(&self.settings) = s.clone();
        *guard(&self.warning) = s.save(&self.settings_path).err().unwrap_or_default();
        self.midi.apply(s); // retries a port that failed to open
        if !gated {
            self.midi.nudge(); // SoundSwitch is likely already running
        }
        Ok(())
    }

    fn rebuild_library_index(&self) {
        if let Some(e) = guard(&self.engine).as_ref() {
            e.rebuild_index();
        }
    }

    fn stop(&self) {
        let _l = guard(&self.lifecycle);
        let e = guard(&self.engine).take();
        if let Some(e) = e {
            *guard(&self.error) = e.stop().unwrap_or_default();
        }
    }
}

/// Emit only on change, plus a one-second heartbeat so the UI can never go stale.
fn should_emit(last: Option<&(Snapshot, Instant)>, snap: &Snapshot, now: Instant) -> bool {
    last.is_none_or(|(s, t)| s != snap || now.duration_since(*t) >= Duration::from_secs(1))
}

fn emit(app: &AppHandle) {
    let _ = app.emit(EVENT, app.state::<App>().snapshot());
}

/// Replaces the global pause shortcut with `key` (empty = none). An error means the OS refused it (usually taken
/// by another app); the old one is already gone.
fn apply_hotkey(app: &AppHandle, key: &str) -> Result<(), String> {
    use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};
    let gs = app.global_shortcut();
    let _ = gs.unregister_all();
    if key.is_empty() {
        return Ok(());
    }
    gs.on_shortcut(key, |app, _, ev| {
        if ev.state() == ShortcutState::Pressed {
            let _ = app.state::<App>().toggle_lighting_paused();
        }
    })
    .map_err(|e| format!("Couldn't register the pause hotkey (another app may be using it): {e}"))
}

/// Reconnects the pause-note listener to the saved port; the mapped note is read at press time.
fn apply_midi_in(app: &AppHandle, port: &str) -> Result<(), String> {
    let h = app.clone();
    app.state::<midi_in::Input>().apply(port, move |msg| {
        let app = h.state::<App>();
        let mapped = {
            let s = guard(&app.settings);
            midi_in::matches(msg, s.pause_midi_note, s.pause_midi_channel)
        };
        if mapped {
            let _ = app.toggle_lighting_paused();
        }
    })
}

#[tauri::command]
fn list_midi_inputs() -> Result<Vec<String>, String> {
    midi_in::ports()
}

#[tauri::command]
fn list_midi_outputs() -> Result<Vec<midi::OutputInfo>, String> {
    midi::outputs()
}

#[tauri::command(async)]
fn learn_midi_note(input: State<midi_in::Input>) -> Result<(u8, u8), String> {
    input.learn()
}

#[tauri::command]
fn cancel_learn_midi_note(input: State<midi_in::Input>) {
    input.cancel_learn();
}

#[tauri::command]
fn get_settings(state: State<App>) -> Settings {
    guard(&state.settings).clone()
}

#[tauri::command]
fn save_settings(app: AppHandle, state: State<App>, settings: Settings) -> Result<(), String> {
    state.save_settings(settings.clone())?;
    let hotkey = apply_hotkey(&app, settings.pause_hotkey.trim());
    hotkey.and(apply_midi_in(&app, &settings.pause_midi_port))
}

#[tauri::command]
fn test_midi_note(state: State<App>, note: u8) -> Result<(), String> {
    state.midi.test_note(note)
}

#[tauri::command]
fn test_midi_group(state: State<App>, group: u8, percent: u8) -> Result<(), String> {
    state.midi.test_group(group, percent)
}

#[tauri::command]
fn test_midi_override(state: State<App>) -> Result<(), String> {
    state.midi.test_override()
}

/// Blocks for the about 16 s the test takes, so it runs off the main thread.
#[tauri::command]
async fn test_midi_clock(state: State<'_, App>, bpm: Option<f64>) -> Result<(), String> {
    let hub = state.midi.clone();
    tauri::async_runtime::spawn_blocking(move || hub.test_clock(bpm.unwrap_or(120.0)))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
fn set_lighting_paused(state: State<App>, paused: bool) -> Result<(), String> {
    state.set_lighting_paused(paused)
}

#[tauri::command(async)]
fn start_bridge(app: AppHandle, state: State<App>, settings: Settings) -> Result<(), String> {
    let r = state.start(&settings);
    emit(&app);
    r
}

#[tauri::command(async)]
fn stop_bridge(app: AppHandle, state: State<App>) {
    state.stop();
    emit(&app);
}

#[tauri::command]
fn export_soundswitch_mapping() -> Result<String, String> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE")) // Windows has no HOME
        .map(PathBuf::from)
        .ok_or("HOME is not set")?;
    let desktop = home.join("Desktop");
    let base = if desktop.is_dir() { desktop } else { home };
    let path = ss_mapping::write_export(&base.join("OSC-to-OS2L-Bridge-SoundSwitch-mapping"))
        .map_err(|e| format!("Couldn't write the mapping file: {e}"))?;
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open")
        .arg("-R")
        .arg(&path)
        .spawn(); // reveal in Finder; non-fatal
    #[cfg(windows)]
    let _ = std::process::Command::new("explorer")
        .arg(format!("/select,{}", path.display()))
        .spawn(); // reveal in Explorer; non-fatal
    Ok(path.display().to_string())
}

#[tauri::command]
fn rebuild_library_index(state: State<App>) {
    state.rebuild_library_index()
}

#[tauri::command]
fn get_status(state: State<App>) -> Snapshot {
    state.snapshot()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .setup(|app| {
            let settings_path = app.path().app_config_dir()?.join("settings.json");
            app.manage(App::init(settings_path));
            let key = guard(&app.state::<App>().settings).pause_hotkey.clone();
            let port = guard(&app.state::<App>().settings).pause_midi_port.clone();
            app.manage(midi_in::Input::default());
            if let Err(e) = apply_hotkey(app.handle(), &key).and(apply_midi_in(app.handle(), &port)) {
                *guard(&app.state::<App>().warning) = e; // shown as a warning until the next settings save
            }
            #[cfg(target_os = "macos")]
            {
                use tauri::menu::{Menu, PredefinedMenuItem, Submenu};
                let h = app.handle();
                // Edit stays: webview copy/paste in text fields only works through it on macOS.
                let menu = Menu::with_items(
                    h,
                    &[
                        &Submenu::with_items(
                            h,
                            "OSC to OS2L Bridge",
                            true,
                            &[
                                &PredefinedMenuItem::about(h, None, None)?,
                                &PredefinedMenuItem::separator(h)?,
                                &PredefinedMenuItem::hide(h, None)?,
                                &PredefinedMenuItem::hide_others(h, None)?,
                                &PredefinedMenuItem::show_all(h, None)?,
                                &PredefinedMenuItem::separator(h)?,
                                &PredefinedMenuItem::quit(h, None)?,
                            ],
                        )?,
                        &Submenu::with_items(
                            h,
                            "Edit",
                            true,
                            &[
                                &PredefinedMenuItem::undo(h, None)?,
                                &PredefinedMenuItem::redo(h, None)?,
                                &PredefinedMenuItem::separator(h)?,
                                &PredefinedMenuItem::cut(h, None)?,
                                &PredefinedMenuItem::copy(h, None)?,
                                &PredefinedMenuItem::paste(h, None)?,
                                &PredefinedMenuItem::select_all(h, None)?,
                            ],
                        )?,
                    ],
                )?;
                app.set_menu(menu)?;
            }
            let handle = app.handle().clone();
            std::thread::spawn(move || {
                let mut last: Option<(Snapshot, Instant)> = None;
                loop {
                    std::thread::sleep(Duration::from_millis(100)); // 10 Hz poll; rates are timed in the engine's tap, not per call
                    let snap = handle.state::<App>().snapshot();
                    let now = Instant::now();
                    if should_emit(last.as_ref(), &snap, now) {
                        let _ = handle.emit(EVENT, &snap);
                        last = Some((snap, now));
                    }
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_settings,
            save_settings,
            list_midi_inputs,
            list_midi_outputs,
            learn_midi_note,
            cancel_learn_midi_note,
            set_lighting_paused,
            test_midi_note,
            test_midi_group,
            test_midi_override,
            test_midi_clock,
            start_bridge,
            stop_bridge,
            export_soundswitch_mapping,
            get_status,
            rebuild_library_index
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_snapshots_are_skipped_until_the_heartbeat() {
        let a = Snapshot::stopped(String::new());
        let t0 = Instant::now();
        assert!(should_emit(None, &a, t0));
        let last = (a.clone(), t0);
        assert!(!should_emit(
            Some(&last),
            &a,
            t0 + Duration::from_millis(750)
        ));
        let mut d = a.clone();
        let deck = |driving| engine::DeckSnap {
            deck: 1,
            title: String::new(),
            artist: String::new(),
            playing: true,
            bpm: 0.0,
            path_status: engine::PathStatus::Matching,
            scripted: false,
            level: None,
            position: None,
            section: String::new(),
            driving,
        };
        d.decks = vec![deck(false)];
        let last_d = (d.clone(), t0);
        let mut d2 = d.clone();
        d2.decks = vec![deck(true)];
        assert!(
            should_emit(Some(&last_d), &d2, t0 + Duration::from_millis(250)),
            "a driver change emits"
        );
        let mut b = a.clone();
        b.reconnects = 1;
        assert!(should_emit(
            Some(&last),
            &b,
            t0 + Duration::from_millis(250)
        ));
        assert!(should_emit(
            Some(&last),
            &a,
            t0 + Duration::from_millis(1000)
        ));
    }
    use settings::Target;
    use std::net::UdpSocket;

    fn free_port() -> u16 {
        UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn cfg(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bridge-app-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d.join("settings.json")
    }

    fn manual(port: u16) -> Settings {
        Settings {
            osc_port: port,
            target: Target::Manual,
            manual_addr: "127.0.0.1:9".into(),
            ..Default::default()
        }
    }

    #[test]
    fn stop_then_start_reuses_the_port() {
        let app = App::init(cfg("cycle"));
        let s = manual(free_port());
        for _ in 0..2 {
            app.start(&s).unwrap();
            assert!(app.snapshot().running);
            app.stop();
            assert!(!app.snapshot().running);
        }
    }

    #[test]
    fn start_while_running_errors_and_does_not_save() {
        let path = cfg("twice");
        let app = App::init(path.clone());
        let s = manual(free_port());
        app.start(&s).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        let other = Settings {
            decks: 2,
            ..s.clone()
        };
        assert_eq!(app.start(&other).unwrap_err(), ALREADY_RUNNING);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
        assert_eq!(guard(&app.settings).decks, 4);
        assert!(
            app.snapshot().last_error.is_empty(),
            "a refused second start is not a failure of the running bridge"
        );
        app.stop();
    }

    #[test]
    fn failed_save_is_a_warning_and_the_bridge_keeps_running() {
        let blocker = cfg("blocker").with_file_name("blocker");
        std::fs::create_dir_all(blocker.parent().unwrap()).unwrap();
        std::fs::write(&blocker, "a file, not a folder").unwrap();
        let app = App::init(blocker.join("settings.json")); // cannot be created
        let s = Settings {
            decks: 2,
            ..manual(free_port())
        };
        app.start(&s).unwrap();
        let snap = app.snapshot();
        assert!(snap.running);
        assert!(
            snap.save_warning.contains("cannot"),
            "{}",
            snap.save_warning
        );
        assert_eq!(
            guard(&app.settings).decks,
            2,
            "memory matches what is running"
        );
        app.stop();
        assert!(
            app.snapshot().save_warning.contains("cannot"),
            "warning outlives the run until a save works"
        );
    }

    #[test]
    fn refused_second_start_keeps_the_running_error_state() {
        let app = App::init(cfg("refuse"));
        app.start(&manual(free_port())).unwrap();
        *guard(&app.error) = "x".into();
        assert_eq!(
            app.start(&Settings {
                decks: 3,
                ..Settings::default()
            })
            .unwrap_err(),
            ALREADY_RUNNING
        );
        assert_eq!(*guard(&app.error), "x");
        app.stop();
    }

    #[test]
    fn snapshot_does_not_wait_for_a_stopping_engine() {
        let app = std::sync::Arc::new(App::init(cfg("stopping")));
        let s = manual(free_port());
        for _ in 0..3 {
            app.start(&s).unwrap();
            let a = app.clone();
            let h = std::thread::spawn(move || a.stop());
            std::thread::sleep(Duration::from_millis(3));
            let t = std::time::Instant::now();
            let _ = app.snapshot();
            assert!(
                t.elapsed() < Duration::from_millis(25),
                "snapshot blocked for {:?}",
                t.elapsed()
            );
            h.join().unwrap();
        }
    }

    #[test]
    fn start_waits_for_a_concurrent_stop() {
        let app = std::sync::Arc::new(App::init(cfg("serial")));
        let s = manual(free_port());
        app.start(&s).unwrap();
        guard(&app.engine).as_mut().unwrap().stop_delay = Duration::from_millis(600);
        let a = app.clone();
        let h = std::thread::spawn(move || a.stop());
        std::thread::sleep(Duration::from_millis(100)); // stop now holds `lifecycle`, mid-join, port still bound
        let t = std::time::Instant::now();
        app.start(&s).unwrap(); // Ok (not "already running", not "address in use") ...
        assert!(
            t.elapsed() >= Duration::from_millis(300),
            "... and only after the stop finished: {:?}",
            t.elapsed()
        );
        assert!(app.snapshot().running);
        h.join().unwrap();
        app.stop();
    }

    #[test]
    fn start_works_right_after_a_crash() {
        let app = App::init(cfg("crash"));
        let s = manual(free_port());
        app.start(&s).unwrap();
        guard(&app.engine)
            .as_ref()
            .unwrap()
            .stop
            .store(true, std::sync::atomic::Ordering::SeqCst); // threads exit
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while !guard(&app.engine).as_ref().unwrap().failed() && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        app.start(&s).unwrap(); // no snapshot in between: start reaps the dead engine itself
        assert!(app.snapshot().running);
        app.stop();
    }

    #[test]
    fn saving_settings_clears_the_save_warning() {
        let app = App::init(cfg("warnclear"));
        *guard(&app.warning) = "cannot save settings: x".into();
        assert!(app.snapshot().save_warning.contains("cannot save"));
        assert!(app
            .save_settings(Settings {
                decks: 3,
                ..Default::default()
            })
            .is_err());
        assert!(
            app.snapshot().save_warning.contains("cannot save"),
            "a rejected save changes nothing"
        );
        app.save_settings(Settings::default()).unwrap();
        assert!(app.snapshot().save_warning.is_empty());
    }

    fn midi_on() -> Settings {
        Settings {
            midi_enabled: true,
            ..Default::default()
        }
    }

    #[test]
    fn lighting_pause_persists_applies_live_and_shows_in_the_snapshot() {
        let (open, log, _) = midi::mock::opener();
        let p = cfg("pause");
        let app = App::init_with(p.clone(), open);
        app.save_settings(midi_on()).unwrap();
        midi::mock::take(&log);
        app.set_lighting_paused(true).unwrap();
        assert!(app.snapshot().lighting_paused);
        assert!(Settings::load(&p).lighting_paused, "persisted");
        app.midi.nudge();
        assert!(midi::mock::take(&log).is_empty());
        app.save_settings(Settings {
            lighting_paused: false,
            ..midi_on()
        })
        .unwrap();
        assert!(!app.snapshot().lighting_paused, "Settings save applies it");
    }

    #[test]
    fn toggle_flips_the_pause_both_ways() {
        let (open, _, _) = midi::mock::opener();
        let app = App::init_with(cfg("toggle"), open);
        app.toggle_lighting_paused().unwrap();
        assert!(app.snapshot().lighting_paused);
        assert!(guard(&app.settings).lighting_paused);
        app.toggle_lighting_paused().unwrap();
        assert!(!app.snapshot().lighting_paused);
    }

    #[test]
    fn midi_port_follows_the_setting_live_without_the_bridge() {
        let (open, log, closed) = midi::mock::opener();
        let app = App::init_with(cfg("midilive"), open);
        assert!(!app.midi.is_open());
        app.save_settings(midi_on()).unwrap();
        assert!(app.midi.is_open(), "opened on save, bridge stopped");
        assert_eq!(midi::mock::take(&log).len(), 8, "connect nudge");
        app.save_settings(Settings::default()).unwrap();
        assert!(!app.midi.is_open());
        assert_eq!(closed.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn midi_port_opens_at_startup_and_survives_bridge_runs() {
        let path = cfg("midistart");
        midi_on().save(&path).unwrap();
        let (open, _, closed) = midi::mock::opener();
        let app = App::init_with(path, open);
        assert!(app.midi.is_open());
        let s = Settings {
            midi_enabled: true,
            ..manual(free_port())
        };
        app.start(&s).unwrap();
        let closes = || closed.load(std::sync::atomic::Ordering::SeqCst);
        app.save_settings(Settings {
            midi_enabled: false,
            ..s.clone()
        })
        .unwrap();
        assert!(!app.midi.is_open() && closes() == 1, "off while running");
        app.save_settings(s).unwrap();
        assert!(
            app.midi.is_open() && app.snapshot().running,
            "on again, no restart"
        );
        app.stop();
        assert!(
            app.midi.is_open() && closes() == 1,
            "stopping keeps the port"
        );
    }

    #[test]
    fn midi_port_failure_is_a_warning_stopped_and_running() {
        let app = App::init_with(cfg("midifail"), midi::mock::failing());
        app.save_settings(midi_on()).unwrap();
        let snap = app.snapshot();
        assert!(!snap.running && snap.warning.contains("no CoreMIDI"));
        app.start(&Settings {
            midi_enabled: true,
            ..manual(free_port())
        })
        .unwrap();
        let snap = app.snapshot();
        assert!(snap.running && snap.warning.contains("no CoreMIDI"));
        assert!(guard(&app.settings).midi_enabled, "the toggle stays on");
        app.stop();
    }

    #[test]
    fn rebuilding_the_index_while_stopped_is_a_safe_noop() {
        let app = App::init(cfg("rebuild-stopped"));
        app.rebuild_library_index();
        let snap = app.snapshot();
        assert_eq!((snap.state, snap.index.building), ("stopped", false));
    }

    #[test]
    fn stop_when_stopped_is_a_noop() {
        let app = App::init(cfg("noop"));
        app.stop();
        let snap = app.snapshot();
        assert_eq!((snap.state, snap.last_error.as_str()), ("stopped", ""));
    }

    #[test]
    fn invalid_start_is_an_error_and_not_saved() {
        let path = cfg("invalid");
        let app = App::init(path.clone());
        let bad = Settings {
            decks: 3,
            ..manual(free_port())
        };
        assert!(app.start(&bad).is_err());
        assert!(!path.exists());
        assert!(app.snapshot().last_error.contains("Decks"));
    }

    #[test]
    fn dead_engine_is_reported_and_cleared() {
        let app = App::init(cfg("dead"));
        app.start(&manual(free_port())).unwrap();
        guard(&app.engine)
            .as_ref()
            .unwrap()
            .stop
            .store(true, std::sync::atomic::Ordering::SeqCst); // threads exit by themselves
        let end = std::time::Instant::now() + Duration::from_secs(5);
        let mut snap = app.snapshot();
        while snap.running && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
            snap = app.snapshot();
        }
        assert_eq!(
            (snap.running, snap.last_error.as_str()),
            (false, "the bridge stopped unexpectedly")
        );
        assert!(guard(&app.engine).is_none());
    }

    #[test]
    fn failed_auto_start_shows_in_status() {
        let held = UdpSocket::bind("0.0.0.0:0").unwrap();
        let port = held.local_addr().unwrap().port();
        let path = cfg("auto");
        Settings {
            auto_start: true,
            ..manual(port)
        }
        .save(&path)
        .unwrap();
        let app = App::init(path);
        let snap = app.snapshot();
        assert!(!snap.running);
        assert!(
            snap.last_error.contains("already in use"),
            "{}",
            snap.last_error
        );
    }
}
