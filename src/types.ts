export type AppIdentity = {
  process_name: string;
  display_name: string;
  window_title: string;
};

export type EventAction = "load" | "open" | "wake" | "hidden" | "close";

export type EventRecord = {
  id: string;
  app: AppIdentity;
  action: EventAction;
  occurred_at: string;
};

export type ActiveSession = {
  app: AppIdentity;
  started_at: string;
  duration_secs: number;
};

export type CurrentStatus = {
  active: ActiveSession | null;
  sampled_at: string;
};

export type DailyAppStat = {
  app: AppIdentity;
  duration_secs: number;
};

export type DailyStats = {
  day: string;
  items: DailyAppStat[];
  total_secs: number;
};

export type TopApp = {
  app: AppIdentity;
  total_secs: number;
};

export type PeriodTopApps = {
  period: string;
  items: TopApp[];
  total_secs: number;
};

export type RunningApp = {
  app: AppIdentity;
  is_foreground: boolean;
  is_hidden: boolean;
  running_secs: number;
};

export type OpenWindow = {
  hwnd: number;
  app: AppIdentity;
  class_name: string;
  is_visible: boolean;
  is_foreground: boolean;
};
