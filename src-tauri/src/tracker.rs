use std::{
  collections::HashMap,
  fs::{self, File, OpenOptions},
  io::{BufRead, BufReader, Write},
  path::{Path, PathBuf},
  process::Command,
  sync::{Arc, Mutex},
  thread,
  time::Duration
};

use chrono::{DateTime, Duration as ChronoDuration, Local, LocalResult, NaiveDate, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};
use uuid::Uuid;
use windows::{
  Win32::{
    Foundation::{BOOL, CloseHandle, FILETIME, HWND, LPARAM, MAX_PATH},
    Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW},
    System::Threading::{
      GetProcessTimes, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION
    },
    UI::WindowsAndMessaging::{
      EnumWindows, GetClassNameW, GetForegroundWindow, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
      IsWindowVisible
    }
  }
};

const USAGE_LOG_FILE: &str = "behavior-log.jsonl";
const EVENT_LOG_FILE: &str = "behavior-events.jsonl";
const POLL_INTERVAL_MS: u64 = 500;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct AppIdentity {
  pub process_name: String,
  #[serde(default)]
  pub display_name: String,
  #[serde(default)]
  pub window_title: String
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageRecord {
  pub id: String,
  pub app: AppIdentity,
  pub start_at: DateTime<Utc>,
  pub end_at: DateTime<Utc>,
  pub duration_secs: i64
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TrackedProcess {
  pid: u32,
  pub app: AppIdentity,
  pub image_path: String,
  pub started_at: DateTime<Utc>,
  pub last_foreground_at: Option<DateTime<Utc>>,
  pub is_hidden: bool,
  pub accumulated_visible_secs: i64,
  pub visible_since: Option<DateTime<Utc>>
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveUsage {
  pub app: AppIdentity,
  pub started_at: DateTime<Utc>,
  pub duration_secs: i64
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageSnapshot {
  pub active: Option<ActiveUsage>,
  pub sampled_at: DateTime<Utc>
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EventAction {
  Load,
  Open,
  Wake,
  Hidden,
  Close
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventRecord {
  pub id: String,
  pub app: AppIdentity,
  pub action: EventAction,
  pub occurred_at: DateTime<Utc>
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DailyAppStat {
  pub app: AppIdentity,
  pub duration_secs: i64
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DailyStats {
  pub day: String,
  pub items: Vec<DailyAppStat>,
  pub total_secs: i64
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopApp {
  pub app: AppIdentity,
  pub total_secs: i64
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeriodTopApps {
  pub period: String,
  pub items: Vec<TopApp>,
  pub total_secs: i64
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunningApp {
  pub app: AppIdentity,
  pub is_foreground: bool,
  pub is_hidden: bool,
  pub running_secs: i64
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenWindow {
  pub hwnd: isize,
  pub app: AppIdentity,
  pub class_name: String,
  pub is_visible: bool,
  pub is_foreground: bool
}

#[derive(Debug, Clone)]
struct AggregatedAppUsage {
  app: AppIdentity,
  duration_secs: i64
}

#[derive(Debug)]
struct RecorderState {
  tracked_processes: HashMap<u32, TrackedProcess>,
  foreground_pid: Option<u32>,
  last_sampled_at: DateTime<Utc>,
  session_started_at: DateTime<Utc>
}

pub struct RecorderHandle {
  app_handle: AppHandle,
  state: Arc<Mutex<RecorderState>>,
  usage_log_path: PathBuf,
  event_log_path: PathBuf
}

impl RecorderHandle {
  pub fn new(app_handle: &AppHandle) -> Result<Self, String> {
    let app_dir = app_handle
      .path()
      .app_data_dir()
      .map_err(|e| format!("failed to resolve app data dir: {e}"))?;

    fs::create_dir_all(&app_dir).map_err(|e| format!("failed to create app data dir: {e}"))?;

    let usage_log_path = app_dir.join(USAGE_LOG_FILE);
    let event_log_path = app_dir.join(EVENT_LOG_FILE);
    ensure_file(&usage_log_path).map_err(|e| format!("failed to initialize usage log file: {e}"))?;
    ensure_file(&event_log_path).map_err(|e| format!("failed to initialize event log file: {e}"))?;
    reset_file(&event_log_path)?;
    let (tracked_processes, foreground_pid) = seed_tracked_processes()?;
    let session_started_at = Utc::now();

    let recorder = Self {
      app_handle: app_handle.clone(),
      state: Arc::new(Mutex::new(RecorderState {
        tracked_processes,
        foreground_pid,
        last_sampled_at: session_started_at,
        session_started_at
      })),
      usage_log_path,
      event_log_path
    };
    recorder.append_load_events_for_seeded_processes()?;

    Ok(recorder)
  }

  pub fn start(self: &Arc<Self>) {
    let recorder = Arc::clone(self);
    thread::spawn(move || loop {
      if let Err(error) = recorder.poll_once() {
        eprintln!("tracker poll failed: {error}");
      }

      thread::sleep(Duration::from_millis(POLL_INTERVAL_MS));
    });
  }

  fn append_load_events_for_seeded_processes(&self) -> Result<(), String> {
    let sampled_at = Utc::now();
    let state = self.state.lock().map_err(|_| "failed to lock recorder state".to_string())?;

    for event in build_load_events(state.tracked_processes.values(), sampled_at) {
      append_event_record(&self.event_log_path, &event)?;
    }

    Ok(())
  }

  pub fn flush_active_session(&self) -> Result<(), String> {
    let mut state = self.state.lock().map_err(|_| "failed to lock recorder state".to_string())?;
    let sampled_at = Utc::now();
    for tracked in state.tracked_processes.drain().map(|(_, process)| process) {
      let record = build_record(tracked.app.clone(), tracked.started_at, sampled_at);
      append_usage_record(&self.usage_log_path, &record)?;
      let event = build_event(tracked.app, EventAction::Close, sampled_at);
      append_event_record(&self.event_log_path, &event)?;
      let _ = self.app_handle.emit("tracker://record-closed", &event);
    }
    state.foreground_pid = None;
    Ok(())
  }

  pub fn get_snapshot(&self) -> UsageSnapshot {
    let sampled_at = Utc::now();
    let active = self.state.lock().ok().and_then(|state| {
      state
        .foreground_pid
        .and_then(|pid| state.tracked_processes.get(&pid).cloned())
        .map(|process| {
          let active_since = process.last_foreground_at.unwrap_or(process.started_at);
          ActiveUsage {
            app: process.app,
            started_at: active_since,
            duration_secs: (sampled_at - active_since).num_seconds().max(0)
          }
        })
    });

    UsageSnapshot { active, sampled_at }
  }

  pub fn get_recent_records(&self, limit: usize) -> Result<Vec<EventRecord>, String> {
    let session_started_at = self
      .state
      .lock()
      .map_err(|_| "failed to lock recorder state".to_string())?
      .session_started_at;
    let mut records = load_event_records(&self.event_log_path)?;
    records.retain(|record| record.occurred_at >= session_started_at);
    records.sort_by(|a, b| b.occurred_at.cmp(&a.occurred_at));
    records.truncate(limit);
    Ok(records)
  }

  pub fn get_daily_stats(&self, day: &str) -> Result<DailyStats, String> {
    let target_day = NaiveDate::parse_from_str(day, "%Y-%m-%d")
      .map_err(|e| format!("invalid day format, expected YYYY-MM-DD: {e}"))?;

    let mut buckets: HashMap<String, AggregatedAppUsage> = HashMap::new();
    for record in self.all_records_including_running()? {
      for (bucket_day, duration_secs) in split_record_by_day(&record) {
        if bucket_day == target_day {
          merge_app_duration(&mut buckets, &record.app, duration_secs);
        }
      }
    }

    let mut items: Vec<DailyAppStat> = buckets
      .into_iter()
      .map(|(_, usage)| DailyAppStat {
        app: usage.app,
        duration_secs: usage.duration_secs
      })
      .collect();
    items.sort_by(|a, b| b.duration_secs.cmp(&a.duration_secs).then_with(|| a.app.process_name.cmp(&b.app.process_name)));
    let total_secs = items.iter().map(|item| item.duration_secs).sum();

    Ok(DailyStats {
      day: day.to_string(),
      items,
      total_secs
    })
  }

  pub fn get_top_apps(&self, limit: usize) -> Result<Vec<TopApp>, String> {
    let mut totals: HashMap<String, AggregatedAppUsage> = HashMap::new();
    for record in self.all_records_including_running()? {
      merge_app_duration(&mut totals, &record.app, record.duration_secs);
    }

    let mut items: Vec<TopApp> = totals
      .into_iter()
      .map(|(_, usage)| TopApp {
        app: usage.app,
        total_secs: usage.duration_secs
      })
      .collect();
    items.sort_by(|a, b| b.total_secs.cmp(&a.total_secs).then_with(|| a.app.process_name.cmp(&b.app.process_name)));
    items.truncate(limit);
    Ok(items)
  }

  pub fn get_period_top_apps(&self, period: &str, limit: usize) -> Result<PeriodTopApps, String> {
    let (range_start, range_end, period_label) = resolve_period_range(period)?;
    let mut totals: HashMap<String, AggregatedAppUsage> = HashMap::new();

    for record in self.all_records_including_running()? {
      let duration_secs = overlap_duration_secs(&record, range_start, range_end);
      if duration_secs > 0 {
        merge_app_duration(&mut totals, &record.app, duration_secs);
      }
    }

    let mut items: Vec<TopApp> = totals
      .into_iter()
      .map(|(_, usage)| TopApp {
        app: usage.app,
        total_secs: usage.duration_secs
      })
      .collect();
    items.sort_by(|a, b| b.total_secs.cmp(&a.total_secs).then_with(|| a.app.process_name.cmp(&b.app.process_name)));
    let total_secs = items.iter().map(|item| item.total_secs).sum();
    items.truncate(limit);

    Ok(PeriodTopApps {
      period: period_label,
      items,
      total_secs
    })
  }

  pub fn get_running_apps(&self) -> Result<Vec<RunningApp>, String> {
    let state = self.state.lock().map_err(|_| "failed to lock recorder state".to_string())?;
    Ok(list_running_apps(state.tracked_processes.values(), state.foreground_pid))
  }

  pub fn launch_app(&self, process_name: &str) -> Result<(), String> {
    let candidates = candidate_launch_commands(process_name);
    for candidate in candidates {
      if Command::new(&candidate).spawn().is_ok() {
        return Ok(());
      }
    }

    Err(format!("failed to launch app for process: {process_name}"))
  }

  fn all_records_including_running(&self) -> Result<Vec<UsageRecord>, String> {
    let mut records = load_usage_records(&self.usage_log_path)?;
    let sampled_at = Utc::now();
    let state = self.state.lock().map_err(|_| "failed to lock recorder state".to_string())?;
    for tracked in state.tracked_processes.values() {
      records.push(build_record(tracked.app.clone(), tracked.started_at, sampled_at));
    }
    Ok(records)
  }

  pub fn get_open_windows(&self) -> Result<Vec<OpenWindow>, String> {
    list_open_windows()
  }

  fn poll_once(&self) -> Result<(), String> {
    let sampled_at = Utc::now();
    let foreground = detect_foreground_process_id()?;
    let running_processes = scan_running_processes()?;
    let mut emitted_events: Vec<EventRecord> = Vec::new();
    let mut closed_records: Vec<UsageRecord> = Vec::new();
    let mut opened_pids = Vec::<u32>::new();

    {
      let mut state = self.state.lock().map_err(|_| "failed to lock recorder state".to_string())?;
      state.last_sampled_at = sampled_at;

      for (pid, process) in &running_processes {
        if let Some(existing) = state.tracked_processes.get_mut(pid) {
          if let Some(action) = refresh_process_visibility(existing, process.is_hidden, sampled_at) {
            emitted_events.push(build_event(existing.app.clone(), action, sampled_at));
          }
        } else if !process.is_hidden {
          let mut tracked = process.clone();
          tracked.accumulated_visible_secs = 0;
          tracked.visible_since = if tracked.is_hidden { None } else { Some(sampled_at) };
          tracked.last_foreground_at = None;
          state.tracked_processes.insert(*pid, tracked);
          let event = build_event(process.app.clone(), EventAction::Open, sampled_at);
          if should_persist_event_record(&event) {
            opened_pids.push(*pid);
          }
          emitted_events.push(event);
        }
      }

      let closed_pids: Vec<u32> = state
        .tracked_processes
        .keys()
        .filter(|pid| !running_processes.contains_key(pid))
        .copied()
        .collect();

      for pid in closed_pids {
        if let Some(process) = state.tracked_processes.remove(&pid) {
          closed_records.push(build_record(process.app.clone(), process.started_at, sampled_at));
          emitted_events.push(build_event(process.app, EventAction::Close, sampled_at));
        }
      }

      if let Some(foreground_pid) = foreground {
        if state.foreground_pid != Some(foreground_pid) {
          if let Some(process) = state.tracked_processes.get_mut(&foreground_pid) {
            if process.last_foreground_at.is_none() {
              process.last_foreground_at = Some(sampled_at);
            }
            if should_emit_wake_event(&opened_pids, foreground_pid) {
              emitted_events.push(build_event(process.app.clone(), EventAction::Wake, sampled_at));
            }
          }
        }
        state.foreground_pid = Some(foreground_pid);
      } else {
        state.foreground_pid = None;
      }
    }

    for record in closed_records {
      append_usage_record(&self.usage_log_path, &record)?;
    }

    for event in emitted_events {
      append_event_record(&self.event_log_path, &event)?;
      self
        .app_handle
        .emit("tracker://record-closed", &event)
        .map_err(|e| format!("failed to emit record event: {e}"))?;
    }

    self
      .app_handle
      .emit("tracker://state-updated", self.get_snapshot())
      .map_err(|e| format!("failed to emit snapshot event: {e}"))?;

    Ok(())
  }
}

fn ensure_file(path: &Path) -> std::io::Result<()> {
  if !path.exists() {
    File::create(path)?;
  }

  Ok(())
}

fn reset_file(path: &Path) -> Result<(), String> {
  File::create(path).map_err(|e| format!("failed to reset file {}: {e}", path.display()))?;
  Ok(())
}

fn append_usage_record(path: &Path, record: &UsageRecord) -> Result<(), String> {
  if !should_track_app_identity(&record.app) {
    return Ok(());
  }

  let serialized = serde_json::to_string(record).map_err(|e| format!("failed to serialize usage record: {e}"))?;
  let mut file = OpenOptions::new()
    .append(true)
    .create(true)
    .open(path)
    .map_err(|e| format!("failed to open log file: {e}"))?;
  writeln!(file, "{serialized}").map_err(|e| format!("failed to write usage record: {e}"))?;
  Ok(())
}

fn load_usage_records(path: &Path) -> Result<Vec<UsageRecord>, String> {
  if !path.exists() {
    return Ok(Vec::new());
  }

  let file = File::open(path).map_err(|e| format!("failed to open log file: {e}"))?;
  let reader = BufReader::new(file);
  let mut records = Vec::new();

  for line in reader.lines() {
    let line = line.map_err(|e| format!("failed to read log line: {e}"))?;
    let normalized_line = line.trim_start_matches('\u{feff}').trim();
    if normalized_line.is_empty() {
      continue;
    }

    let mut record: UsageRecord = match serde_json::from_str(normalized_line) {
      Ok(record) => record,
      Err(error) => {
        eprintln!("skipping invalid usage log line in {}: {error}", path.display());
        continue;
      }
    };
    normalize_app_identity(&mut record.app);
    if should_track_app_identity(&record.app) {
      records.push(record);
    }
  }

  Ok(records)
}

fn append_event_record(path: &Path, record: &EventRecord) -> Result<(), String> {
  if !should_track_app_identity(&record.app) || !should_persist_event_record(record) {
    return Ok(());
  }

  let serialized = serde_json::to_string(record).map_err(|e| format!("failed to serialize event record: {e}"))?;
  let mut file = OpenOptions::new()
    .append(true)
    .create(true)
    .open(path)
    .map_err(|e| format!("failed to open event log file: {e}"))?;
  writeln!(file, "{serialized}").map_err(|e| format!("failed to write event record: {e}"))?;
  Ok(())
}

fn should_persist_event_record(record: &EventRecord) -> bool {
  match record.action {
    EventAction::Load | EventAction::Open => !record.app.window_title.trim().is_empty(),
    _ => true
  }
}

fn load_event_records(path: &Path) -> Result<Vec<EventRecord>, String> {
  if !path.exists() {
    return Ok(Vec::new());
  }

  let file = File::open(path).map_err(|e| format!("failed to open event log file: {e}"))?;
  let reader = BufReader::new(file);
  let mut records = Vec::new();

  for line in reader.lines() {
    let line = line.map_err(|e| format!("failed to read event log line: {e}"))?;
    let normalized_line = line.trim_start_matches('\u{feff}').trim();
    if normalized_line.is_empty() {
      continue;
    }

    let mut record: EventRecord = match serde_json::from_str(normalized_line) {
      Ok(record) => record,
      Err(error) => {
        eprintln!("skipping invalid event log line in {}: {error}", path.display());
        continue;
      }
    };
    normalize_app_identity(&mut record.app);
    if should_track_app_identity(&record.app) {
      records.push(record);
    }
  }

  Ok(records)
}

fn build_record(app: AppIdentity, start_at: DateTime<Utc>, end_at: DateTime<Utc>) -> UsageRecord {
  let safe_end = if end_at < start_at { start_at } else { end_at };
  UsageRecord {
    id: Uuid::new_v4().to_string(),
    app,
    start_at,
    end_at: safe_end,
    duration_secs: (safe_end - start_at).num_seconds().max(0)
  }
}

fn build_event(app: AppIdentity, action: EventAction, occurred_at: DateTime<Utc>) -> EventRecord {
  EventRecord {
    id: Uuid::new_v4().to_string(),
    app,
    action,
    occurred_at
  }
}

fn split_record_by_day(record: &UsageRecord) -> Vec<(NaiveDate, i64)> {
  let start_local = record.start_at.with_timezone(&Local);
  let end_local = record.end_at.with_timezone(&Local);
  let mut current_day = start_local.date_naive();
  let end_day = end_local.date_naive();
  let mut result = Vec::new();

  loop {
    let day_start = to_local_datetime(current_day, 0, 0, 0);
    let next_day_start = day_start + ChronoDuration::days(1);
    let segment_start = start_local.max(day_start);
    let segment_end = end_local.min(next_day_start);
    let duration_secs = (segment_end - segment_start).num_seconds().max(0);
    if duration_secs > 0 {
      result.push((current_day, duration_secs));
    }

    if current_day >= end_day {
      break;
    }

    current_day = current_day.succ_opt().unwrap_or(end_day);
  }

  result
}

fn to_local_datetime(day: NaiveDate, hour: u32, minute: u32, second: u32) -> DateTime<Local> {
  let naive = day.and_hms_opt(hour, minute, second).unwrap_or_else(|| day.and_hms_opt(0, 0, 0).unwrap());
  match Local.from_local_datetime(&naive) {
    LocalResult::Single(value) => value,
    LocalResult::Ambiguous(first, _) => first,
    LocalResult::None => Local::now()
  }
}

fn candidate_launch_commands(process_name: &str) -> Vec<String> {
  let base = process_name.trim().to_lowercase();
  let without_ext = base.strip_suffix(".exe").unwrap_or(&base);
  vec![
    process_name.to_string(),
    format!("{without_ext}.exe"),
    without_ext.to_string()
  ]
}

fn resolve_period_range(period: &str) -> Result<(DateTime<Utc>, DateTime<Utc>, String), String> {
  let today = Local::now().date_naive();

  match period {
    "last24hours" => {
      let end = Utc::now();
      let start = end - ChronoDuration::hours(24);
      Ok((start, end, "近一天".to_string()))
    }
    "last7days" => {
      let start_day = today - ChronoDuration::days(6);
      let (start, _) = local_day_bounds(start_day);
      let (_, end) = local_day_bounds(today);
      Ok((start, end, "近一周".to_string()))
    }
    "last30days" => {
      let start_day = today - ChronoDuration::days(29);
      let (start, _) = local_day_bounds(start_day);
      let (_, end) = local_day_bounds(today);
      Ok((start, end, "近一月".to_string()))
    }
    _ => Err(format!("unsupported period: {period}"))
  }
}

fn local_day_bounds(day: NaiveDate) -> (DateTime<Utc>, DateTime<Utc>) {
  let start_local = to_local_datetime(day, 0, 0, 0);
  let end_local = start_local + ChronoDuration::days(1);
  (start_local.with_timezone(&Utc), end_local.with_timezone(&Utc))
}

fn overlap_duration_secs(record: &UsageRecord, range_start: DateTime<Utc>, range_end: DateTime<Utc>) -> i64 {
  let segment_start = record.start_at.max(range_start);
  let segment_end = record.end_at.min(range_end);
  (segment_end - segment_start).num_seconds().max(0)
}

fn normalize_app_identity(app: &mut AppIdentity) {
  if app.display_name.trim().is_empty() {
    app.display_name = fallback_display_name(&app.process_name);
  }
}

fn should_track_app_identity(app: &AppIdentity) -> bool {
  let process_name = app.process_name.trim().to_lowercase();
  if process_name.is_empty() {
    return false;
  }

  let hidden_processes = [
    "applicationframehost.exe",
    "backgroundtaskhost.exe",
    "conhost.exe",
    "csrss.exe",
    "ctfmon.exe",
    "dllhost.exe",
    "dwm.exe",
    "explorer.exe",
    "fontdrvhost.exe",
    "lockapp.exe",
    "runtimebroker.exe",
    "searchhost.exe",
    "searchindexer.exe",
    "shellexperiencehost.exe",
    "sihost.exe",
    "smartscreen.exe",
    "startmenuexperiencehost.exe",
    "svchost.exe",
    "taskhostw.exe",
    "textinputhost.exe",
    "widgets.exe",
    "windows-behavior-recorder.exe",
    "winlogon.exe",
    "wudfhost.exe"
  ];

  if hidden_processes.contains(&process_name.as_str()) {
    return false;
  }

  let hidden_keywords = [
    " broker",
    " crashpad",
    " helper",
    " host",
    " provider",
    "service",
    "shell experience",
    "search",
    " updater",
    "widget",
    "input host",
    "menu experience"
  ];
  let display_name = app.display_name.trim().to_lowercase();
  let combined = format!("{process_name} {display_name}");
  if hidden_keywords.iter().any(|keyword| combined.contains(keyword)) {
    return false;
  }

  let hidden_suffixes = [
    "_service",
    "_helper",
    "_broker",
    "_updater",
    "_provider",
    "service.exe",
    "helper.exe",
    "broker.exe",
    "updater.exe",
    "handler.exe"
  ];

  !hidden_suffixes.iter().any(|suffix| process_name.ends_with(suffix))
}

fn should_show_running_app(process: &TrackedProcess) -> bool {
  let app = &process.app;
  if !should_track_app_identity(app) {
    return false;
  }

  let process_name = app.process_name.trim().to_lowercase();
  let image_path = process.image_path.trim().to_lowercase().replace('/', "\\");
  let is_windows_binary = image_path.starts_with("c:\\windows\\");
  let is_system_app = image_path.contains("\\windows\\systemapps\\") || image_path.contains("\\program files\\windowsapps\\");
  let allowed_windows_apps = ["notepad.exe", "mspaint.exe", "taskmgr.exe", "mstsc.exe"];

  if is_system_app {
    return false;
  }

  if is_windows_binary && !allowed_windows_apps.contains(&process_name.as_str()) {
    return false;
  }

  true
}

fn seed_tracked_processes() -> Result<(HashMap<u32, TrackedProcess>, Option<u32>), String> {
  let mut tracked_processes = scan_running_processes()?
    .into_iter()
    .filter(|(_, process)| !process.is_hidden)
    .collect::<HashMap<_, _>>();
  let foreground_pid = detect_foreground_process_id()?;
  let seeded_at = Utc::now();
  for process in tracked_processes.values_mut() {
    process.accumulated_visible_secs = 0;
    process.visible_since = if process.is_hidden { None } else { Some(seeded_at) };
  }
  if let Some(pid) = foreground_pid {
    if let Some(process) = tracked_processes.get_mut(&pid) {
      process.last_foreground_at = Some(seeded_at);
    }
  }
  Ok((tracked_processes, foreground_pid))
}

fn refresh_process_visibility(
  process: &mut TrackedProcess,
  is_hidden: bool,
  sampled_at: DateTime<Utc>
) -> Option<EventAction> {
  if process.is_hidden == is_hidden {
    return None;
  }

  if is_hidden {
    if let Some(visible_since) = process.visible_since.take() {
      process.accumulated_visible_secs += (sampled_at - visible_since).num_seconds().max(0);
    }
    process.is_hidden = true;
    Some(EventAction::Hidden)
  } else {
    process.is_hidden = false;
    if process.visible_since.is_none() {
      process.visible_since = Some(sampled_at);
    }
    None
  }
}

fn list_open_windows() -> Result<Vec<OpenWindow>, String> {
  let foreground = unsafe { GetForegroundWindow() };
  let mut windows = Vec::<OpenWindow>::new();
  let windows_ptr = &mut windows as *mut Vec<OpenWindow>;

  unsafe {
    EnumWindows(Some(enum_windows_collect_open_windows), LPARAM(windows_ptr as isize))
      .map_err(|e| format!("failed to enumerate windows: {e}"))?;
  }

  for item in &mut windows {
    item.is_foreground = foreground == HWND(item.hwnd as *mut core::ffi::c_void);
  }

  windows.sort_by(|a, b| {
    b.is_foreground
      .cmp(&a.is_foreground)
      .then_with(|| b.is_visible.cmp(&a.is_visible))
      .then_with(|| a.app.display_name.cmp(&b.app.display_name))
      .then_with(|| a.app.window_title.cmp(&b.app.window_title))
  });

  Ok(windows)
}

unsafe extern "system" fn enum_windows_collect_open_windows(hwnd: HWND, lparam: LPARAM) -> BOOL {
  if hwnd.0.is_null() {
    return true.into();
  }

  let title = match get_window_title(hwnd) {
    Ok(value) if !value.trim().is_empty() => value,
    _ => return true.into()
  };

  let class_name = get_window_class_name(hwnd).unwrap_or_default();
  let is_visible = unsafe { IsWindowVisible(hwnd).as_bool() };
  if !is_user_facing_window(hwnd, &title, &class_name) {
    return true.into();
  }
  let windows = &mut *(lparam.0 as *mut Vec<OpenWindow>);

  if let Ok((_, process_name, display_name, _, _)) = get_process_metadata(hwnd) {
    if !process_name.trim().is_empty() {
      windows.push(OpenWindow {
        hwnd: hwnd.0 as isize,
        app: AppIdentity {
          process_name,
          display_name,
          window_title: title
        },
        class_name,
        is_visible,
        is_foreground: false
      });
    }
  }

  true.into()
}

fn list_running_apps<'a>(
  tracked_processes: impl Iterator<Item = &'a TrackedProcess>,
  foreground: Option<u32>
) -> Vec<RunningApp> {
  let mut apps = HashMap::<String, RunningApp>::new();

  for process in tracked_processes {
    if !should_show_running_app(process) {
      continue;
    }

    let is_foreground = foreground == Some(process.pid);
    let running_secs = process.accumulated_visible_secs
      + process
        .visible_since
        .map(|visible_since| (Utc::now() - visible_since).num_seconds().max(0))
        .unwrap_or(0);
    apps
      .entry(process.app.process_name.to_lowercase())
      .and_modify(|item| {
        item.is_foreground = item.is_foreground || is_foreground;
        item.is_hidden = item.is_hidden && process.is_hidden;
        item.running_secs = item.running_secs.max(running_secs);
        if item.app.display_name.trim().is_empty() && !process.app.display_name.trim().is_empty() {
          item.app.display_name = process.app.display_name.clone();
        }
      })
      .or_insert(RunningApp {
        app: process.app.clone(),
        is_foreground,
        is_hidden: process.is_hidden,
        running_secs
      });
  }

  let mut items: Vec<RunningApp> = apps.into_values().collect();
  items.sort_by(|a, b| {
    b.is_foreground
      .cmp(&a.is_foreground)
      .then_with(|| a.is_hidden.cmp(&b.is_hidden))
      .then_with(|| a.app.display_name.cmp(&b.app.display_name))
  });

  items
}

fn should_emit_wake_event(opened_pids: &[u32], foreground_pid: u32) -> bool {
  !opened_pids.contains(&foreground_pid)
}

fn build_load_events<'a>(
  tracked_processes: impl Iterator<Item = &'a TrackedProcess>,
  sampled_at: DateTime<Utc>
) -> Vec<EventRecord> {
  tracked_processes
    .map(|process| build_event(process.app.clone(), EventAction::Load, sampled_at))
    .collect()
}

fn scan_running_processes() -> Result<HashMap<u32, TrackedProcess>, String> {
  let mut processes = HashMap::<u32, TrackedProcess>::new();
  let processes_ptr = &mut processes as *mut HashMap<u32, TrackedProcess>;

  unsafe {
    EnumWindows(Some(enum_windows_collect_processes), LPARAM(processes_ptr as isize))
      .map_err(|e| format!("failed to enumerate windows: {e}"))?;
  }

  Ok(processes)
}

unsafe extern "system" fn enum_windows_collect_processes(hwnd: HWND, lparam: LPARAM) -> BOOL {
  if hwnd.0.is_null() {
    return true.into();
  }

  let title = match get_window_title(hwnd) {
    Ok(value) if !value.trim().is_empty() => value,
    _ => return true.into()
  };
  let class_name = get_window_class_name(hwnd).unwrap_or_default();
  let is_visible = unsafe { IsWindowVisible(hwnd).as_bool() };
  if !is_user_facing_window(hwnd, &title, &class_name) {
    return true.into();
  }

  let processes = &mut *(lparam.0 as *mut HashMap<u32, TrackedProcess>);

  if let Ok((process_id, process_name, display_name, image_path, started_at)) = get_process_metadata(hwnd) {
    if !process_name.trim().is_empty() {
      let app = AppIdentity {
        process_name: process_name.clone(),
        display_name,
        window_title: title.clone()
      };
      processes
        .entry(process_id)
        .and_modify(|process| {
          process.is_hidden = process.is_hidden && !is_visible;
          if process.app.display_name.trim().is_empty() && !app.display_name.trim().is_empty() {
            process.app.display_name = app.display_name.clone();
          }
          if process.app.window_title.trim().is_empty() && !app.window_title.trim().is_empty() {
            process.app.window_title = app.window_title.clone();
          }
        })
        .or_insert(TrackedProcess {
          pid: process_id,
          app,
          image_path,
          started_at,
          last_foreground_at: None,
          is_hidden: !is_visible,
          accumulated_visible_secs: 0,
          visible_since: if is_visible { Some(started_at) } else { None }
        });
    }
  }

  true.into()
}

fn detect_foreground_process_id() -> Result<Option<u32>, String> {
  let hwnd = unsafe { GetForegroundWindow() };
  if hwnd.0.is_null() {
    return Ok(None);
  }

  let title = get_window_title(hwnd)?;
  if title.trim().is_empty() {
    return Ok(None);
  }
  let class_name = get_window_class_name(hwnd)?;
  if !is_user_facing_window(hwnd, &title, &class_name) {
    return Ok(None);
  }

  let mut process_id = 0u32;
  unsafe {
    GetWindowThreadProcessId(hwnd, Some(&mut process_id));
  }

  if process_id == 0 {
    Ok(None)
  } else {
    Ok(Some(process_id))
  }
}

fn merge_app_duration(
  buckets: &mut HashMap<String, AggregatedAppUsage>,
  app: &AppIdentity,
  duration_secs: i64
) {
  let key = app.process_name.to_lowercase();
  let entry = buckets.entry(key).or_insert_with(|| AggregatedAppUsage {
    app: app.clone(),
    duration_secs: 0
  });
  entry.duration_secs += duration_secs;

  if entry.app.window_title.trim().is_empty() && !app.window_title.trim().is_empty() {
    entry.app.window_title = app.window_title.clone();
  }

  if entry.app.display_name.trim().is_empty() && !app.display_name.trim().is_empty() {
    entry.app.display_name = app.display_name.clone();
  }
}

fn query_file_display_name(path: &Path) -> Option<String> {
  let wide_path = to_wide(path.to_string_lossy().as_ref());
  let size = unsafe { GetFileVersionInfoSizeW(windows::core::PCWSTR(wide_path.as_ptr()), None) };
  if size == 0 {
    return None;
  }

  let mut buffer = vec![0u8; size as usize];
  unsafe {
    GetFileVersionInfoW(
      windows::core::PCWSTR(wide_path.as_ptr()),
      0,
      size,
      buffer.as_mut_ptr() as *mut core::ffi::c_void
    )
    .ok()?;
  }

  let mut translation_ptr = std::ptr::null_mut();
  let mut translation_len = 0u32;
  let translation_key = to_wide("\\VarFileInfo\\Translation");
  let has_translation = unsafe {
    VerQueryValueW(
      buffer.as_ptr() as *const core::ffi::c_void,
      windows::core::PCWSTR(translation_key.as_ptr()),
      &mut translation_ptr,
      &mut translation_len
    )
    .as_bool()
  };

  if has_translation && translation_len >= 4 {
    let translation = unsafe { std::slice::from_raw_parts(translation_ptr as *const u16, 2) };
    let lang = translation[0];
    let codepage = translation[1];

    for field in ["FileDescription", "ProductName"] {
      let query = format!("\\StringFileInfo\\{lang:04x}{codepage:04x}\\{field}");
      if let Some(value) = query_version_string(&buffer, &query) {
        return Some(value);
      }
    }
  }

  for field in [
    "\\StringFileInfo\\040904b0\\FileDescription",
    "\\StringFileInfo\\040904b0\\ProductName"
  ] {
    if let Some(value) = query_version_string(&buffer, field) {
      return Some(value);
    }
  }

  None
}

fn query_version_string(buffer: &[u8], query: &str) -> Option<String> {
  let query_wide = to_wide(query);
  let mut value_ptr = std::ptr::null_mut();
  let mut value_len = 0u32;
  let found = unsafe {
    VerQueryValueW(
      buffer.as_ptr() as *const core::ffi::c_void,
      windows::core::PCWSTR(query_wide.as_ptr()),
      &mut value_ptr,
      &mut value_len
    )
    .as_bool()
  };

  if !found || value_ptr.is_null() || value_len == 0 {
    return None;
  }

  let raw = unsafe { std::slice::from_raw_parts(value_ptr as *const u16, value_len as usize) };
  let value = String::from_utf16_lossy(raw).trim_matches('\0').trim().to_string();
  if value.is_empty() { None } else { Some(value) }
}

fn query_process_started_at(handle: windows::Win32::Foundation::HANDLE) -> Result<DateTime<Utc>, String> {
  let mut creation_time = FILETIME::default();
  let mut exit_time = FILETIME::default();
  let mut kernel_time = FILETIME::default();
  let mut user_time = FILETIME::default();

  unsafe { GetProcessTimes(handle, &mut creation_time, &mut exit_time, &mut kernel_time, &mut user_time) }
    .map_err(|e| format!("failed to query process times: {e}"))?;

  Ok(filetime_to_datetime_utc(creation_time))
}

fn filetime_to_u64(filetime: FILETIME) -> u64 {
  ((filetime.dwHighDateTime as u64) << 32) | (filetime.dwLowDateTime as u64)
}

fn filetime_to_datetime_utc(filetime: FILETIME) -> DateTime<Utc> {
  let ticks = filetime_to_u64(filetime) as i128;
  let windows_epoch_offset = 116_444_736_000_000_000i128;
  let unix_100ns = (ticks - windows_epoch_offset).max(0);
  let secs = (unix_100ns / 10_000_000) as i64;
  let nanos = ((unix_100ns % 10_000_000) * 100) as u32;
  DateTime::<Utc>::from_timestamp(secs, nanos).unwrap_or_else(Utc::now)
}

fn fallback_display_name(process_name: &str) -> String {
  let trimmed = process_name.trim();
  let without_ext = trimmed.strip_suffix(".exe").unwrap_or(trimmed);
  let normalized = without_ext.replace(['_', '-'], " ");
  if normalized.is_empty() {
    return trimmed.to_string();
  }

  normalized
    .split_whitespace()
    .map(|part| {
      let mut chars = part.chars();
      match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => String::new()
      }
    })
    .collect::<Vec<_>>()
    .join(" ")
}

fn to_wide(value: &str) -> Vec<u16> {
  value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn get_window_title(hwnd: HWND) -> Result<String, String> {
  let len = unsafe { GetWindowTextLengthW(hwnd) };
  if len <= 0 {
    return Ok(String::new());
  }

  let mut buffer = vec![0u16; (len + 1) as usize];
  let read = unsafe { GetWindowTextW(hwnd, &mut buffer) };
  if read < 0 {
    return Err("failed to read window title".to_string());
  }

  Ok(String::from_utf16_lossy(&buffer[..read as usize]).trim().to_string())
}

fn get_window_class_name(hwnd: HWND) -> Result<String, String> {
  let mut buffer = vec![0u16; 256];
  let read = unsafe { GetClassNameW(hwnd, &mut buffer) };
  if read == 0 {
    return Ok(String::new());
  }

  Ok(String::from_utf16_lossy(&buffer[..read as usize]).trim().to_string())
}

fn is_user_facing_window(hwnd: HWND, title: &str, class_name: &str) -> bool {
  if hwnd.0.is_null() {
    return false;
  }

  let normalized_title = title.trim().to_lowercase();
  if normalized_title.is_empty() {
    return false;
  }

  let ignored_titles = ["program manager", "default ime", "msctfime ui", "windows 输入体验"];
  if ignored_titles.contains(&normalized_title.as_str()) {
    return false;
  }

  let normalized_class = class_name.trim().to_lowercase();
  let ignored_classes = [
    "progman",
    "workerw",
    "shell_traywnd",
    "notifyiconoverflowwindow",
    "tooltips_class32",
    "windows.ui.input.inputsite.windowclass",
    "xamlexplorerhostislandwindow"
  ];

  !ignored_classes.contains(&normalized_class.as_str())
}

fn get_process_metadata(hwnd: HWND) -> Result<(u32, String, String, String, DateTime<Utc>), String> {
  let mut process_id = 0u32;
  unsafe {
    GetWindowThreadProcessId(hwnd, Some(&mut process_id));
  }
  if process_id == 0 {
    return Ok((0, String::new(), String::new(), String::new(), Utc::now()));
  }

  let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id) }
    .map_err(|e| format!("failed to open process: {e}"))?;

  let result = query_process_metadata(handle, process_id);
  unsafe {
    let _ = CloseHandle(handle);
  }

  result
}

fn query_process_metadata(
  handle: windows::Win32::Foundation::HANDLE,
  process_id: u32
) -> Result<(u32, String, String, String, DateTime<Utc>), String> {
  let mut size = MAX_PATH;
  let mut buffer = vec![0u16; size as usize];

  unsafe { QueryFullProcessImageNameW(handle, PROCESS_NAME_FORMAT(0), windows::core::PWSTR(buffer.as_mut_ptr()), &mut size) }
    .map_err(|e| format!("failed to query process image path: {e}"))?;

  let path = String::from_utf16_lossy(&buffer[..size as usize]);
  let process_name = Path::new(&path)
    .file_name()
    .map(|name| name.to_string_lossy().to_string())
    .unwrap_or_else(|| path.clone());
  let display_name = query_file_display_name(Path::new(&path))
    .unwrap_or_else(|| fallback_display_name(&process_name));
  let started_at = query_process_started_at(handle)?;

  Ok((process_id, process_name, display_name, path, started_at))
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::{
    env,
    fs,
    sync::atomic::{AtomicU64, Ordering}
  };

  static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

  fn unique_temp_file(name: &str) -> PathBuf {
    let unique = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    env::temp_dir().join(format!("windows-behavior-recorder-{name}-{unique}.jsonl"))
  }

  fn sample_app(process_name: &str) -> AppIdentity {
    AppIdentity {
      process_name: process_name.to_string(),
      display_name: fallback_display_name(process_name),
      window_title: String::new()
    }
  }

  fn sample_process(started_at: DateTime<Utc>) -> TrackedProcess {
    TrackedProcess {
      pid: 42,
      app: sample_app("Trae CN.exe"),
      image_path: "C:\\Program Files\\Trae\\Trae CN.exe".to_string(),
      started_at,
      last_foreground_at: None,
      is_hidden: false,
      accumulated_visible_secs: 0,
      visible_since: Some(started_at)
    }
  }

  fn sample_process_with(
    pid: u32,
    process_name: &str,
    display_name: &str,
    running_secs: i64,
    is_hidden: bool,
    foreground: bool
  ) -> TrackedProcess {
    let now = Utc::now();
    let visible_since = if is_hidden {
      None
    } else {
      Some(now - ChronoDuration::seconds(running_secs.max(0)))
    };

    TrackedProcess {
      pid,
      app: AppIdentity {
        process_name: process_name.to_string(),
        display_name: display_name.to_string(),
        window_title: String::new()
      },
      image_path: format!("C:\\Apps\\{process_name}"),
      started_at: now - ChronoDuration::seconds(running_secs.max(0)),
      last_foreground_at: if foreground { Some(now) } else { None },
      is_hidden,
      accumulated_visible_secs: 0,
      visible_since
    }
  }

  #[test]
  fn reset_file_truncates_existing_content() {
    let path = unique_temp_file("reset");
    fs::write(&path, "old-content").expect("should write fixture");

    reset_file(&path).expect("should reset file");

    let content = fs::read_to_string(&path).expect("should read reset file");
    assert_eq!(content, "");

    let _ = fs::remove_file(path);
  }

  #[test]
  fn load_event_records_ignores_bom_and_invalid_lines() {
    let path = unique_temp_file("events");
    let content = concat!(
      "\u{feff}",
      "{\"id\":\"1\",\"app\":{\"process_name\":\"Weixin.exe\",\"display_name\":\"Weixin\",\"window_title\":\"\"},\"action\":\"open\",\"occurred_at\":\"2026-03-24T14:21:50Z\"}\n",
      "not-json\n",
      "{\"id\":\"2\",\"app\":{\"process_name\":\"Telegram.exe\",\"display_name\":\"Telegram Desktop\",\"window_title\":\"\"},\"action\":\"wake\",\"occurred_at\":\"2026-03-24T14:23:41Z\"}\n"
    );

    fs::write(&path, content).expect("should write event fixture");

    let records = load_event_records(&path).expect("should parse valid lines");

    assert_eq!(records.len(), 2);
    assert_eq!(records[0].app.process_name, "Weixin.exe");
    assert_eq!(records[0].action, EventAction::Open);
    assert_eq!(records[1].app.process_name, "Telegram.exe");
    assert_eq!(records[1].action, EventAction::Wake);

    let _ = fs::remove_file(path);
  }

  #[test]
  fn refresh_process_visibility_hiding_accumulates_time_and_emits_hidden() {
    let start = Utc::now() - ChronoDuration::seconds(120);
    let mut process = sample_process(start);
    let sampled_at = start + ChronoDuration::seconds(75);

    let action = refresh_process_visibility(&mut process, true, sampled_at);

    assert_eq!(action, Some(EventAction::Hidden));
    assert!(process.is_hidden);
    assert_eq!(process.visible_since, None);
    assert_eq!(process.accumulated_visible_secs, 75);
  }

  #[test]
  fn refresh_process_visibility_showing_restores_visible_since_without_event() {
    let start = Utc::now() - ChronoDuration::seconds(120);
    let mut process = sample_process(start);
    process.is_hidden = true;
    process.visible_since = None;
    process.accumulated_visible_secs = 30;
    let sampled_at = start + ChronoDuration::seconds(90);

    let action = refresh_process_visibility(&mut process, false, sampled_at);

    assert_eq!(action, None);
    assert!(!process.is_hidden);
    assert_eq!(process.visible_since, Some(sampled_at));
    assert_eq!(process.accumulated_visible_secs, 30);
  }

  #[test]
  fn should_emit_wake_event_is_false_for_newly_opened_foreground_app() {
    assert!(!should_emit_wake_event(&[7, 9], 7));
    assert!(should_emit_wake_event(&[7, 9], 11));
  }

  #[test]
  fn list_running_apps_aggregates_duplicates_and_sorts_by_foreground_then_name() {
    let process_a1 = sample_process_with(1, "Weixin.exe", "Weixin", 120, false, false);
    let mut process_a2 = sample_process_with(2, "Weixin.exe", "Weixin", 30, true, false);
    process_a2.accumulated_visible_secs = 30;
    let process_b = sample_process_with(3, "Telegram.exe", "Telegram Desktop", 60, false, true);

    let apps = list_running_apps([&process_a1, &process_a2, &process_b].into_iter(), Some(3));

    assert_eq!(apps.len(), 2);
    assert_eq!(apps[0].app.process_name, "Telegram.exe");
    assert!(apps[0].is_foreground);
    assert_eq!(apps[1].app.process_name, "Weixin.exe");
    assert!(!apps[1].is_foreground);
    assert!(!apps[1].is_hidden);
    assert!(apps[1].running_secs >= 120);
  }

  #[test]
  fn build_load_events_creates_load_event_for_each_tracked_process() {
    let sampled_at = Utc::now();
    let process_a = sample_process_with(1, "Weixin.exe", "Weixin", 120, false, false);
    let process_b = sample_process_with(2, "Telegram.exe", "Telegram Desktop", 60, false, false);

    let events = build_load_events([&process_a, &process_b].into_iter(), sampled_at);

    assert_eq!(events.len(), 2);
    assert_eq!(events[0].action, EventAction::Load);
    assert_eq!(events[0].occurred_at, sampled_at);
    assert_eq!(events[0].app.process_name, "Weixin.exe");
    assert_eq!(events[1].action, EventAction::Load);
    assert_eq!(events[1].app.process_name, "Telegram.exe");
  }
}
