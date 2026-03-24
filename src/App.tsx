import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { CurrentStatus, EventAction, EventRecord, PeriodTopApps, RunningApp } from "./types";

type PeriodKey = "last24hours" | "last7days" | "last30days";

type PeriodTab = {
  key: PeriodKey;
  label: string;
};

type ListedApp = RunningApp & {
  is_closed: boolean;
};

type ListedAppInput = Partial<RunningApp> &
  Pick<RunningApp, "app"> & {
    is_closed?: boolean;
  };

const periodTabs: PeriodTab[] = [
  { key: "last24hours", label: "近一天" },
  { key: "last7days", label: "近一周" },
  { key: "last30days", label: "近一月" }
];

function shouldIgnoreApp(processName?: string): boolean {
  const normalized = processName?.trim().toLowerCase() ?? "";
  return normalized === "windows-behavior-recorder.exe";
}

function mergeListedApps(current: ListedApp[], incoming: ListedAppInput[]): ListedApp[] {
  const merged = new Map(current.map((item) => [item.app.process_name, item] as const));

  for (const item of incoming) {
    if (shouldIgnoreApp(item.app.process_name)) {
      continue;
    }

    const existing = merged.get(item.app.process_name);
    merged.set(item.app.process_name, {
      app: item.app,
      is_foreground: item.is_foreground ?? existing?.is_foreground ?? false,
      is_hidden: item.is_hidden ?? existing?.is_hidden ?? false,
      running_secs:
        item.running_secs !== undefined
          ? Math.max(item.running_secs, existing?.running_secs ?? 0)
          : existing?.running_secs ?? 0,
      is_closed: item.is_closed ?? existing?.is_closed ?? true
    });
  }

  return Array.from(merged.values());
}

function formatDuration(seconds: number): string {
  const total = Math.max(0, Math.floor(seconds));
  const hours = Math.floor(total / 3600);
  const minutes = Math.floor((total % 3600) / 60);
  const secs = total % 60;
  return [hours, minutes, secs].map((value) => String(value).padStart(2, "0")).join(":");
}

function formatDateTime(value?: string | null): string {
  if (!value) {
    return "--";
  }

  return new Date(value).toLocaleString("zh-CN", {
    hour12: false,
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit"
  });
}

function getActionLabel(action: EventAction): string {
  switch (action) {
    case "load":
      return "加载";
    case "open":
      return "打开";
    case "wake":
      return "唤起";
    case "hidden":
      return "隐藏";
    case "close":
      return "关闭";
    default:
      return action;
  }
}

function App() {
  const [activePeriod, setActivePeriod] = useState<PeriodKey>("last24hours");
  const [logFilter, setLogFilter] = useState<string>("all");
  const [recordsError, setRecordsError] = useState<string>("");
  const [status, setStatus] = useState<CurrentStatus | null>(null);
  const [records, setRecords] = useState<EventRecord[]>([]);
  const [runningApps, setRunningApps] = useState<ListedApp[]>([]);
  const [periodStats, setPeriodStats] = useState<Record<PeriodKey, PeriodTopApps | null>>({
    last24hours: null,
    last7days: null,
    last30days: null
  });

  async function loadStatus() {
    const next = await invoke<CurrentStatus>("get_current_status");
    setStatus(next);
  }

  async function loadRecords() {
    try {
      const next = await invoke<EventRecord[]>("get_recent_records");
      setRecords(next);
      setRecordsError("");
      setRunningApps((current) =>
        mergeListedApps(
          current,
          next.map((record) => ({
            app: record.app
          }))
        )
      );
    } catch (error) {
      setRecordsError(error instanceof Error ? error.message : String(error));
    }
  }

  async function loadRunningApps() {
    const next = await invoke<RunningApp[]>("get_running_apps");
    setRunningApps((current) => {
      const merged = mergeListedApps(
        current,
        next.map((item) => ({
          ...item,
          is_closed: false
        }))
      );
      const liveProcessNames = new Set(next.map((item) => item.app.process_name));

      return merged.map((item) =>
        liveProcessNames.has(item.app.process_name)
          ? item
          : {
              ...item,
              is_closed: true,
              is_foreground: false,
              is_hidden: false
            }
      );
    });
  }

  async function loadPeriodTopApps(period: PeriodKey) {
    const next = await invoke<PeriodTopApps>("get_period_top_apps", { period, limit: 8 });
    setPeriodStats((current) => ({ ...current, [period]: next }));
  }

  async function loadAllPeriodTopApps() {
    await Promise.all(periodTabs.map((period) => loadPeriodTopApps(period.key)));
  }

  async function refreshAll() {
    await Promise.all([loadStatus(), loadRecords(), loadRunningApps(), loadAllPeriodTopApps()]);
  }

  useEffect(() => {
    refreshAll();

    const timer = window.setInterval(() => {
      loadStatus();
      loadRecords();
      loadRunningApps();
      loadAllPeriodTopApps();
    }, 1000);

    const unlistenPromise = Promise.all([
      listen("tracker://record-closed", () => {
        loadRecords();
        loadRunningApps();
        loadAllPeriodTopApps();
      }),
      listen("tracker://state-updated", () => {
        loadStatus();
        loadRecords();
        loadRunningApps();
      })
    ]);

    return () => {
      window.clearInterval(timer);
      void unlistenPromise.then((fns) => fns.forEach((fn) => fn()));
    };
  }, []);

  const activeApp = status?.active?.app ?? null;
  const logAppFilters = Array.from(
    new Map(
      [
        activeApp && !shouldIgnoreApp(activeApp.process_name) ? [activeApp.process_name, activeApp.display_name] : null,
        ...runningApps
          .filter((item) => !shouldIgnoreApp(item.app.process_name))
          .map((item) => [item.app.process_name, item.app.display_name] as const),
        ...records
          .filter((record) => !shouldIgnoreApp(record.app.process_name))
          .map((record) => [record.app.process_name, record.app.display_name] as const)
      ].filter(Boolean) as Array<readonly [string, string]>
    ).entries()
  ).map(([processName, displayName]) => ({ processName, displayName }));
  useEffect(() => {
    if (logFilter === "all") {
      return;
    }

    if (!logAppFilters.some((app) => app.processName === logFilter)) {
      setLogFilter("all");
    }
  }, [logFilter, logAppFilters]);
  const visibleRecords =
    (logFilter === "all" ? records : records.filter((record) => record.app.process_name === logFilter)).slice(0, 10);
  const activePeriodStats = periodStats[activePeriod];
  const activePeriodItems = (activePeriodStats?.items ?? []).slice(0, 10);
  const activePeriodMax = Math.max(...activePeriodItems.map((item) => item.total_secs), 1);
  const runningAppList = [...runningApps].filter((item) => !shouldIgnoreApp(item.app.process_name)).sort((a, b) => {
    if (b.running_secs !== a.running_secs) {
      return b.running_secs - a.running_secs;
    }

    return a.app.process_name < b.app.process_name ? -1 : a.app.process_name > b.app.process_name ? 1 : 0;
  });
  const runningAppMax = Math.max(...runningAppList.map((item) => item.running_secs), 1);

  return (
    <div className="dashboard">
      <header className="dashboard-header">
        <p className="eyebrow">App Tracker</p>
        <h1>应用使用追踪器</h1>
        <p className="muted">记录 Windows 应用使用行为，查看实时日志与周期统计。</p>
      </header>

      <main className="dashboard-layout">
        <section className="left-column">
          <article className="panel">
            <div className="panel-head">
              <h3>应用列表</h3>
              <span>{runningAppList.length} 个应用</span>
            </div>

            <div className="running-list">
              {runningAppList.map((item) => (
                <div className="running-card" key={item.app.process_name}>
                  <div className="running-copy">
                    <div className="running-title">
                      <strong>{item.app.display_name}</strong>
                      {item.is_closed && <span className="status-badge">关闭</span>}
                      {item.is_hidden && <span className="status-badge">隐藏</span>}
                    </div>
                  </div>
                  <div className="running-metric">
                    <div className="running-bar-track">
                      <div
                        className="running-bar-fill"
                        style={{ width: `${Math.max((item.running_secs / runningAppMax) * 100, 8)}%` }}
                      />
                    </div>
                    <strong>{formatDuration(item.running_secs)}</strong>
                  </div>
                </div>
              ))}
              {runningAppList.length === 0 && <p className="empty">当前没有正在跟踪的应用</p>}
            </div>
          </article>

          <article className="panel">
            <div className="panel-head">
              <h3>实时日志</h3>
              <span>{logFilter === "all" ? `最近 ${records.length} 条` : `${visibleRecords.length} 条筛选结果`}</span>
            </div>

            <div className="filter-strip">
              <button
                type="button"
                className={`filter-chip ${logFilter === "all" ? "active" : ""}`}
                onClick={() => setLogFilter("all")}
              >
                全部
              </button>
              {logAppFilters.map((app) => (
                <button
                  key={app.processName}
                  type="button"
                  className={`filter-chip ${logFilter === app.processName ? "active" : ""}`}
                  onClick={() => setLogFilter(app.processName)}
                >
                  {app.displayName}
                </button>
              ))}
            </div>

            <div className="record-list">
              {recordsError && <p className="empty">日志加载失败：{recordsError}</p>}
              {visibleRecords.map((record) => (
                <div className="record-card" key={record.id}>
                  <div className="record-main">
                    <strong>{record.app.display_name}</strong>
                    <span>{formatDateTime(record.occurred_at)}</span>
                  </div>
                  <div className="record-action">
                    <span
                      className={`action-badge action-${record.action}`}
                    >
                      {getActionLabel(record.action)}
                    </span>
                  </div>
                </div>
              ))}
              {visibleRecords.length === 0 && <p className="empty">当前筛选条件下还没有日志记录</p>}
            </div>
          </article>
        </section>

        <aside className="right-column">
          <article className="panel">
            <div className="panel-head">
              <h3>周期 Top 统计</h3>
              <span>{activePeriodStats?.period ?? "加载中"} Top 10</span>
            </div>

            <div className="tab-strip">
              {periodTabs.map((period) => (
                <button
                  key={period.key}
                  type="button"
                  className={`tab-chip ${activePeriod === period.key ? "active" : ""}`}
                  onClick={() => setActivePeriod(period.key)}
                >
                  {period.label}
                </button>
              ))}
            </div>

            <div className="stats-list">
              {activePeriodItems.map((item) => (
                <div className="stats-row" key={item.app.process_name}>
                  <div className="stats-copy">
                    <strong>{item.app.display_name}</strong>
                  </div>
                  <div className="stats-bar-track">
                    <div
                      className="stats-bar-fill"
                      style={{ width: `${Math.max((item.total_secs / activePeriodMax) * 100, 6)}%` }}
                    />
                  </div>
                  <strong>{formatDuration(item.total_secs)}</strong>
                </div>
              ))}
              {activePeriodItems.length === 0 && <p className="empty">这个周期里还没有统计结果</p>}
            </div>
          </article>

          <article className="panel">
            <div className="panel-head">
              <h3>说明</h3>
            </div>
            <div className="muted info-groups">
              <section className="info-group">
                <strong>应用列表</strong>
                <ul className="info-list">
                  <li>当前会话中只要被检测到，就会加入列表并保留。</li>
                  <li>应用关闭后不会移出，而是显示“关闭”标签。</li>
                  <li>列表按累计时长倒序展示。</li>
                </ul>
              </section>

              <section className="info-group">
                <strong>实时日志</strong>
                <ul className="info-list">
                  <li>从打开统计器之后开始记录。</li>
                  <li>启动时已在运行的应用记为“加载”。</li>
                  <li>后续按“打开 / 唤醒 / 隐藏 / 关闭”记录动作。</li>
                  <li>每个筛选项最多展示最近 10 条。</li>
                </ul>
              </section>

              <section className="info-group">
                <strong>周期统计</strong>
                <ul className="info-list">
                  <li>基于已记录的使用数据汇总。</li>
                  <li>支持近一天、近一周、近一月三个时间范围。</li>
                  <li>每个周期展示用时最高的 Top 10 应用。</li>
                </ul>
              </section>
            </div>
          </article>
        </aside>
      </main>
    </div>
  );
}

export default App;
