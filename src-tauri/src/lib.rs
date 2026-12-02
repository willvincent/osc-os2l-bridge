mod engine;
mod settings;

use engine::{Engine, Snapshot};
use settings::Settings;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, State};

const EVENT: &str = "bridge-status";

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
    fn snapshot(&self) -> Snapshot {
        let mut eng = guard(&self.engine);
        if eng.as_ref().is_some_and(Engine::failed) {
            let err = eng.take().and_then(Engine::stop).unwrap_or_else(|| "the bridge stopped unexpectedly".into());
            *guard(&self.error) = err;
        }
        match eng.as_ref() {
            Some(e) => e.snapshot(),
            None => Snapshot::stopped(guard(&self.error).clone()),
        }
    }

    fn start(&self, s: &Settings) -> Result<(), String> {
        let mut eng = guard(&self.engine);
        if eng.is_some() {
            return Ok(());
        }
        match Engine::start(s) {
            Ok(e) => {
                *eng = Some(e);
                guard(&self.error).clear();
                Ok(())
            }
            Err(msg) => {
                *guard(&self.error) = msg.clone();
                Err(msg)
            }
        }
    }

    fn stop(&self) {
        if let Some(e) = guard(&self.engine).take() {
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

/// Validates, saves and starts with the given settings.
#[tauri::command]
async fn start_bridge(app: AppHandle, state: State<'_, App>, settings: Settings) -> Result<(), String> {
    settings.validate().inspect_err(|e| *guard(&state.error) = e.clone())?;
    settings.save(&state.settings_path)?;
    *guard(&state.settings) = settings.clone();
    let r = state.start(&settings);
    emit(&app);
    r
}

#[tauri::command]
async fn stop_bridge(app: AppHandle, state: State<'_, App>) -> Result<(), String> {
    state.stop();
    emit(&app);
    Ok(())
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
            let settings = Settings::load(&settings_path);
            let auto = settings.auto_start;
            app.manage(App { settings_path, settings: Mutex::new(settings.clone()), engine: Mutex::new(None), error: Mutex::new(String::new()) });
            if auto {
                let _ = app.state::<App>().start(&settings); // a failure shows up in the status
            }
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
