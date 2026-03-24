mod tracker;

use std::sync::Arc;

use tauri::{Manager, State};
use tracker::{DailyStats, EventRecord, OpenWindow, PeriodTopApps, RecorderHandle, RunningApp, TopApp, UsageSnapshot};

struct AppState {
  recorder: Arc<RecorderHandle>
}

#[tauri::command]
fn get_current_status(state: State<'_, AppState>) -> UsageSnapshot {
  state.recorder.get_snapshot()
}

#[tauri::command]
fn get_recent_records(state: State<'_, AppState>, limit: Option<usize>) -> Result<Vec<EventRecord>, String> {
  state.recorder.get_recent_records(limit.unwrap_or(usize::MAX))
}

#[tauri::command]
fn get_daily_stats(state: State<'_, AppState>, day: String) -> Result<DailyStats, String> {
  state.recorder.get_daily_stats(&day)
}

#[tauri::command]
fn get_top_apps(state: State<'_, AppState>, limit: Option<usize>) -> Result<Vec<TopApp>, String> {
  state.recorder.get_top_apps(limit.unwrap_or(8))
}

#[tauri::command]
fn get_period_top_apps(
  state: State<'_, AppState>,
  period: String,
  limit: Option<usize>
) -> Result<PeriodTopApps, String> {
  state.recorder.get_period_top_apps(&period, limit.unwrap_or(8))
}

#[tauri::command]
fn get_running_apps(state: State<'_, AppState>) -> Result<Vec<RunningApp>, String> {
  state.recorder.get_running_apps()
}

#[tauri::command]
fn get_open_windows(state: State<'_, AppState>) -> Result<Vec<OpenWindow>, String> {
  state.recorder.get_open_windows()
}

#[tauri::command]
fn launch_app(state: State<'_, AppState>, process_name: String) -> Result<(), String> {
  state.recorder.launch_app(&process_name)
}

pub fn run() {
  tauri::Builder::default()
    .setup(|app| {
      let handle = app.handle().clone();
      let recorder = Arc::new(RecorderHandle::new(&handle)?);
      recorder.start();
      app.manage(AppState { recorder });
      Ok(())
    })
    .on_window_event(|window, event| {
      if let tauri::WindowEvent::CloseRequested { .. } = event {
        let app = window.app_handle();
        if let Some(state) = app.try_state::<AppState>() {
          let _ = state.recorder.flush_active_session();
        }
      }
    })
    .invoke_handler(tauri::generate_handler![
      get_current_status,
      get_recent_records,
      get_daily_stats,
      get_top_apps,
      get_period_top_apps,
      get_running_apps,
      get_open_windows,
      launch_app
    ])
    .run(tauri::generate_context!())
    .expect("error while running tauri application");
}
