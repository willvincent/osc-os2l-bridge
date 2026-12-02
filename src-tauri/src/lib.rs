mod engine;
mod settings;

use engine::{Engine, Snapshot};
use settings::Settings;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, State};

const EVENT: &str = "bridge-status";
const ALREADY_RUNNING: &str = "already running";

struct App {
    settings_path: PathBuf,
    settings: Mutex<Settings>,
    engine: Mutex<Option<Engine>>,
    /// Why the last start (or the engine itself) failed; shown while stopped.
    error: Mutex<String>,
}

fn guard<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl App {
    /// Loads settings and, if `auto_start` is on, starts; a failed auto-start shows up in the status.
    fn init(settings_path: PathBuf) -> App {
        let settings = Settings::load(&settings_path);
        let app = App { settings_path, settings: Mutex::new(settings.clone()), engine: Mutex::new(None), error: Mutex::new(String::new()) };
        if settings.auto_start {
            let _ = app.start(&settings);
        }
        app
    }

    fn snapshot(&self) -> Snapshot {
        // join outside the lock: stopping takes a few hundred ms
        let dead = {
            let mut eng = guard(&self.engine);
            if eng.as_ref().is_some_and(Engine::failed) { eng.take() } else { None }
        };
        if let Some(e) = dead {
            *guard(&self.error) = e.stop().unwrap_or_else(|| "the bridge stopped unexpectedly".into());
        }
        match guard(&self.engine).as_ref() {
            Some(e) => e.snapshot(),
            None => Snapshot::stopped(guard(&self.error).clone()),
        }
    }

    /// Validates, starts and then saves `s`. Nothing is saved if it is already running or cannot start.
    fn start(&self, s: &Settings) -> Result<(), String> {
        let r = self.try_start(s);
        if let Err(e) = &r {
            if e != ALREADY_RUNNING {
                *guard(&self.error) = e.clone();
            }
        }
        r
    }

    fn try_start(&self, s: &Settings) -> Result<(), String> {
        s.validate()?;
        let mut eng = guard(&self.engine);
        if eng.is_some() {
            return Err(ALREADY_RUNNING.into());
        }
        *eng = Some(Engine::start(s)?);
        drop(eng);
        guard(&self.error).clear();
        *guard(&self.settings) = s.clone();
        s.save(&self.settings_path)
    }

    fn stop(&self) {
        let e = guard(&self.engine).take();
        if let Some(e) = e {
            *guard(&self.error) = e.stop().unwrap_or_default();
        }
    }
}

fn emit(app: &AppHandle) {
    let _ = app.emit(EVENT, app.state::<App>().snapshot());
}

#[tauri::command]
fn get_settings(state: State<App>) -> Settings {
    guard(&state.settings).clone()
}

#[tauri::command]
fn save_settings(state: State<App>, settings: Settings) -> Result<(), String> {
    settings.validate()?;
    settings.save(&state.settings_path)?;
    *guard(&state.settings) = settings;
    Ok(())
}

#[tauri::command]
fn start_bridge(app: AppHandle, state: State<App>, settings: Settings) -> Result<(), String> {
    let r = state.start(&settings);
    emit(&app);
    r
}

#[tauri::command]
fn stop_bridge(app: AppHandle, state: State<App>) {
    state.stop();
    emit(&app);
}

#[tauri::command]
fn get_status(state: State<App>) -> Snapshot {
    state.snapshot()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .setup(|app| {
            let settings_path = app.path().app_config_dir()?.join("settings.json");
            app.manage(App::init(settings_path));
            let handle = app.handle().clone();
            std::thread::spawn(move || loop {
                std::thread::sleep(Duration::from_secs(1));
                emit(&handle);
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![get_settings, save_settings, start_bridge, stop_bridge, get_status])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;
    use settings::Target;
    use std::net::UdpSocket;

    fn free_port() -> u16 {
        UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    fn cfg(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bridge-app-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d.join("settings.json")
    }

    fn manual(port: u16) -> Settings {
        Settings { osc_port: port, target: Target::Manual, manual_addr: "127.0.0.1:9".into(), ..Default::default() }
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
        let other = Settings { decks: 2, ..s.clone() };
        assert_eq!(app.start(&other).unwrap_err(), ALREADY_RUNNING);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
        assert_eq!(guard(&app.settings).decks, 4);
        assert!(app.snapshot().last_error.is_empty(), "a refused second start is not a failure of the running bridge");
        app.stop();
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
        let bad = Settings { decks: 3, ..manual(free_port()) };
        assert!(app.start(&bad).is_err());
        assert!(!path.exists());
        assert!(app.snapshot().last_error.contains("Decks"));
    }

    #[test]
    fn dead_engine_is_reported_and_cleared() {
        let app = App::init(cfg("dead"));
        app.start(&manual(free_port())).unwrap();
        guard(&app.engine).as_ref().unwrap().stop.store(true, std::sync::atomic::Ordering::SeqCst); // threads exit by themselves
        let end = std::time::Instant::now() + Duration::from_secs(5);
        let mut snap = app.snapshot();
        while snap.running && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
            snap = app.snapshot();
        }
        assert_eq!((snap.running, snap.last_error.as_str()), (false, "the bridge stopped unexpectedly"));
        assert!(guard(&app.engine).is_none());
    }

    #[test]
    fn failed_auto_start_shows_in_status() {
        let held = UdpSocket::bind("0.0.0.0:0").unwrap();
        let port = held.local_addr().unwrap().port();
        let path = cfg("auto");
        Settings { auto_start: true, ..manual(port) }.save(&path).unwrap();
        let app = App::init(path);
        let snap = app.snapshot();
        assert!(!snap.running);
        assert!(snap.last_error.contains("already in use"), "{}", snap.last_error);
    }
}
