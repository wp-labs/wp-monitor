import { Activity, lazy, Suspense, useCallback, useEffect, useEffectEvent, useMemo, useRef, useState } from "react";
import {
  App, Button, DatePicker, Divider, Input, InputNumber, Pagination, Segmented, Space, Spin, Switch, Tabs, Typography,
} from "antd";
import {
  Ban,
  CalendarRange,
  ChartLine,
  ChevronDown,
  CodeXml,
  Database,
  FileText,
  Inbox,
  Maximize2,
  Minimize2,
  RadioTower,
  SendHorizontal,
} from "lucide-react";

const WfMonitor = lazy(() => import('@/views/components/monitor/WfMonitor'));
import { useTranslation } from "react-i18next";
import dayjs, { type Dayjs } from "dayjs";

import {
  applyMetricsToSnapshot,
  clampPage,
  fmtCount,
  fmtRate,
} from "@/views/components/monitor/flowHelpers";
import TimeSeriesChart from "@/views/components/monitor/TimeSeriesChart";
import ScopeTrendPanel from "@/views/components/monitor/ScopeTrendPanel";
import ThemeSwitcher from "@/views/components/monitor/ThemeSwitcher";
import LanguageSwitcher from "@/views/components/monitor/LanguageSwitcher";
import { getPalette } from "@/views/components/monitor/chartPalette";
import {
  clearMissedLogs,
  exportMissedLogs,
  fetchMissedLogs,
  fetchMetrics,
  fetchNodeDetail,
  fetchNodeTimeSeries,
  fetchPackagesTimeSeries,
  fetchParseTimeSeries,
  fetchSnapshot,
  fetchVersion,
} from "@/services/monitor";
import type { TimeSeriesMetricMode } from "@/services/monitor";
import type {
  LayerSnapshot,
  NodeDetail,
  NodeTimeSeries,
  VlogRecord,
} from "@/types/monitor";
import { ApiError } from "@/types/monitor";
import { useTheme } from "@/context/ThemeContext";
import logoDarkUrl from "@/assets/logo-dark.png";
import logoLightUrl from "@/assets/logo-light.png";

const QUICK_RANGES = [
  { key: "5m", minutes: 5 },
  { key: "30m", minutes: 30 },
  { key: "1h", minutes: 60 },
  { key: "6h", minutes: 360 },
  { key: "today" },
  { key: "week" },
] as const;
const MISS_PAGE_SIZE = 10;
const MISS_FULLSCREEN_PAGE_SIZE = 24;
const MAX_AUTO_REFRESH_MS = 24 * 60 * 60 * 1000;
const REALTIME_END_LAG_MS = 5000;
const PACKAGE_ICON_TONES = ["mint", "amber", "sky"] as const;

function escapeSpecialChars(str: string): string {
  return str
    .replace(/\\/g, '\\\\')
    .replace(/\n/g, '\\n')
    .replace(/\r/g, '\\r')
    .replace(/\t/g, '\\t');
}

const { RangePicker } = DatePicker;
type QuickRangeKey = (typeof QUICK_RANGES)[number]["key"];
type TimeRangeKey = QuickRangeKey | "custom";

type LegendType =
  | "source"
  | "package"
  | "log"
  | "group"
  | "sink"
  | "miss"
  | null;
type ParseSearchItem =
  | {
    key: string;
    type: "package";
    packageId: string;
    packageName: string;
    label: string;
  }
  | {
    key: string;
    type: "log";
    packageId: string;
    packageName: string;
    logId: string;
    logName: string;
    label: string;
  };
type ScopeSeriesRequest = {
  scope: "parse" | "source" | "sink";
  packageName?: string;
  sinkGroup?: string;
};
type DetailTrendMetricMode = TimeSeriesMetricMode;
type RefreshRange = { start: string; end: string };

function toIsoByMinutesAgo(minutes: number) {
  return new Date(Date.now() - REALTIME_END_LAG_MS - minutes * 60 * 1000).toISOString();
}

function nowWithLagMs() {
  return Date.now() - REALTIME_END_LAG_MS;
}

function nowWithLagIso() {
  return new Date(nowWithLagMs()).toISOString();
}

function toDateFromIso(v: string) {
  const date = new Date(v);
  if (Number.isNaN(date.getTime())) return null;
  return date;
}

function normalizeNodePillText(
  name: string,
  labels: { source: string; parse: string; sink: string },
) {
  if (name === "__source__") return labels.source;
  if (name === "__parse__") return labels.parse;
  if (name === "__sink__") return labels.sink;
  return name;
}

function resolveTimeRange(currentStart: string, currentEnd: string) {
  const startMs = new Date(currentStart).getTime();
  const endMs = new Date(currentEnd).getTime();
  if (!Number.isFinite(startMs) || !Number.isFinite(endMs) || startMs >= endMs) {
    const end = nowWithLagIso();
    const fallbackStart = new Date(new Date(end).getTime() - 5 * 60 * 1000).toISOString();
    let start = Number.isFinite(startMs) ? currentStart : fallbackStart;
    if (new Date(start).getTime() >= new Date(end).getTime()) start = fallbackStart;
    return { start, end };
  }
  return { start: currentStart, end: currentEnd };
}

function toChartRangeMs(startIso: string, endIso: string) {
  const startMs = new Date(startIso).getTime();
  const endMs = new Date(endIso).getTime();
  if (!Number.isFinite(startMs) || !Number.isFinite(endMs) || startMs >= endMs) {
    return { xMin: undefined, xMax: undefined };
  }
  return { xMin: startMs, xMax: endMs };
}

// 仅对去重键排序，保留原始请求和展示顺序。
function packageSignature(filters: Array<{ packageName: string; ruleNames: string[] }>) {
  return JSON.stringify(filters.map(({ packageName, ruleNames }) =>
    JSON.stringify([packageName, [...ruleNames].sort()]),
  ).sort());
}

function filterLogsByMode(
  logs: Array<{ name: string; metrics: { log_rate_eps: number } }>,
  mode: "withData" | "noData",
) {
  return logs.filter((log) =>
    mode === "withData"
      ? log.metrics.log_rate_eps > 0
      : log.metrics.log_rate_eps === 0,
  );
}

function selectedRuleNames(snapshot: LayerSnapshot | null, packageName: string, filter: "withData" | "noData") {
  const pkg = snapshot?.parses.find((p) => p.package_name === packageName);
  return pkg && filterLogsByMode(pkg.logs, filter).map((log) => log.name);
}

function buildQuickRange(key: string) {
  const now = new Date(nowWithLagMs());
  if (key === "today") {
    const start = new Date(now.getFullYear(), now.getMonth(), now.getDate());
    return { start: start.toISOString(), end: now.toISOString() };
  }
  if (key === "yesterday") {
    const start = new Date(
      now.getFullYear(),
      now.getMonth(),
      now.getDate() - 1,
    );
    const end = new Date(now.getFullYear(), now.getMonth(), now.getDate());
    return { start: start.toISOString(), end: end.toISOString() };
  }
  if (key === "week") {
    const start = new Date(now.getTime() - 7 * 24 * 60 * 60 * 1000);
    return { start: start.toISOString(), end: now.toISOString() };
  }
  const selected = QUICK_RANGES.find((item) => item.key === key && "minutes" in item);
  if (!selected || !("minutes" in selected)) return null;
  const end = now;
  const start = new Date(end.getTime() - selected.minutes * 60 * 1000);
  return { start: start.toISOString(), end: end.toISOString() };
}

function resolveAutoRefreshRange(
  rangeKey: TimeRangeKey,
  currentStart: string,
  currentEnd: string,
): RefreshRange {
  if (rangeKey === "custom") {
    return resolveTimeRange(currentStart, currentEnd);
  }
  return buildQuickRange(rangeKey) ?? resolveTimeRange(currentStart, currentEnd);
}

export default function WpMonitorPage() {
  const { t } = useTranslation();
  const { theme, accentColor } = useTheme();

  const logoUrl = theme === 'light-modern' ? logoLightUrl : logoDarkUrl;
  const formatRate2 = useCallback((v: number) => `${v.toFixed(2)} e/s`, []);
  const formatCount2 = useCallback((v: number) => `${Math.max(0, Math.round(v))}`, []);
  const layerLabels = useMemo(
    () => ({
      source: t("monitor.layer.source"),
      parse: t("monitor.layer.parse"),
      sink: t("monitor.layer.sink"),
    }),
    [t],
  );
  const normalizeNodePill = useCallback(
    (name: string) => normalizeNodePillText(name, layerLabels),
    [layerLabels],
  );

  const [activeTab, setActiveTab] = useState<'pipeline' | 'engine'>('pipeline');
  const engineRangeChanged = useRef(false);
  const [appVersion, setAppVersion] = useState("");
  const [snapshot, setSnapshot] = useState<LayerSnapshot | null>(null);
  const [startTime, setStartTime] = useState(() => toIsoByMinutesAgo(5));
  const [endTime, setEndTime] = useState(() => nowWithLagIso());
  const [error, setError] = useState("");
  const { message, modal } = App.useApp();

  const [selectedNode, setSelectedNode] = useState("");
  const [hoveredNode, setHoveredNode] = useState("");
  const [sweepNode, setSweepNode] = useState("");
  const [detail, setDetail] = useState<NodeDetail | null>(null);
  const [detailNodePill, setDetailNodePill] = useState("");
  const [detailViewMode, setDetailViewMode] = useState<"node" | "scope">(
    "node",
  );
  const [series, setSeries] = useState<NodeTimeSeries | null>(null);
  const [parseSeriesList, setParseSeriesList] = useState<NodeTimeSeries[] | null>(
    null,
  );
  const [hiddenScopeSeriesNames, setHiddenScopeSeriesNames] = useState<string[]>(
    [],
  );
  const [scopeSeriesRequest, setScopeSeriesRequest] =
    useState<ScopeSeriesRequest | null>(null);
  const [detailStartTime, setDetailStartTime] = useState("");
  const [detailEndTime, setDetailEndTime] = useState("");
  const [drawerLoading, setDrawerLoading] = useState(false);
  const [drawerError, setDrawerError] = useState("");
  const [detailPanelHeight, setDetailPanelHeight] = useState(290);
  const [detailFullscreen, setDetailFullscreen] = useState(false);
  const [missLogsLoading, setMissLogsLoading] = useState(false);
  const [missLogsError, setMissLogsError] = useState("");
  const [missLogs, setMissLogs] = useState<VlogRecord[]>([]);
  const [missTotal, setMissTotal] = useState(0);
  const [missPage, setMissPage] = useState(1);
  const [missExporting, setMissExporting] = useState(false);
  const [missClearing, setMissClearing] = useState(false);
  const [missSource, setMissSource] = useState<"vlog" | "file">(() => {
    const saved = localStorage.getItem("missSource");
    if (saved === "file" || saved === "vlog") return saved;
    return "vlog";
  });

  const [expandedPackages, setExpandedPackages] = useState<string[]>([]);
  const [expandedGroups, setExpandedGroups] = useState<string[]>([]);

  const [activeRangeKey, setActiveRangeKey] = useState<TimeRangeKey>("5m");
  const [pendingRange, setPendingRange] = useState<{ key: TimeRangeKey; long: boolean } | null>(null);
  const [draftStart, setDraftStart] = useState<Date | null>(() =>
    toDateFromIso(toIsoByMinutesAgo(5)),
  );
  const [draftEnd, setDraftEnd] = useState<Date | null>(() =>
    toDateFromIso(nowWithLagIso()),
  );
  const [refreshIntervalSec, setRefreshIntervalSec] = useState(5);
  const [refreshIntervalInput, setRefreshIntervalInput] = useState("5");
  const [refreshSpin, setRefreshSpin] = useState(false);
  const [detailTrendAutoRefresh, setDetailTrendAutoRefresh] = useState(true);
  const [detailTrendMetricMode, setDetailTrendMetricMode] =
    useState<DetailTrendMetricMode>("rate");
  const [isRangePickerOpen, setIsRangePickerOpen] = useState(false);
  const [isTimeDraftDirty, setIsTimeDraftDirty] = useState(false);

  const [parseFilter, setParseFilter] = useState<"withData" | "noData">("withData");
  const [sourceFilter, setSourceFilter] = useState<"withData" | "noData">("withData");
  const [sinkFilter, setSinkFilter] = useState<"withData" | "noData">("withData");
  const PARSE_PAGE_SIZE = 20;
  const [requestedParsePage, setParsePage] = useState(1);
  const scopeModeRef = useRef<"log" | "package">("log");
  const initialScopeOpened = useRef(false);
  const snapshotRef = useRef(snapshot);
  snapshotRef.current = snapshot;
  // 拓扑用 gen 丢弃过期响应；scope 用计数防止与拓扑同时打 VM。
  const pipelineLoad = useRef({ gen: 0, topology: false, scope: 0 });
  const [refreshFailed, setRefreshFailed] = useState(false);
  const snapshotRequest = useRef<AbortController | null>(null);
  const beginTopology = () => {
    snapshotRequest.current?.abort();
    snapshotRequest.current = null;
    setPendingRange(null);
    const gen = ++pipelineLoad.current.gen;
    pipelineLoad.current.topology = true;
    return gen;
  };
  const topologyAlive = (gen: number) => gen === pipelineLoad.current.gen;
  const endTopology = (gen: number) => {
    if (topologyAlive(gen)) {
      pipelineLoad.current.topology = false;
      setPendingRange(null);
    }
  };
  const invalidateTopology = () => {
    snapshotRequest.current?.abort();
    pipelineLoad.current.gen += 1;
    pipelineLoad.current.topology = false;
  };
  const parseFilterRef = useRef(parseFilter);
  parseFilterRef.current = parseFilter;
  const [parseQuery, setParseQuery] = useState("");
  const [parseSearchOpen, setParseSearchOpen] = useState(false);
  const [parseSearchActiveIndex, setParseSearchActiveIndex] = useState(0);
  const [parseSearchTargetPkgIds, setParseSearchTargetPkgIds] = useState<
    string[] | null
  >(null);
  const parseSearchRef = useRef<HTMLDivElement | null>(null);
  const detailPanelRef = useRef<HTMLElement | null>(null);
  const refreshSpinTimerRef = useRef<number | null>(null);
  const resizeStateRef = useRef<{ startY: number; startHeight: number } | null>(
    null,
  );
  const scopeSeriesColorMapRef = useRef<Map<string, string>>(new Map());
  const scopeSeriesColorCursorRef = useRef(0);
  const detailRequestSeqRef = useRef(0);
  const packageRequest = useRef<AbortController | null>(null);
  const missSourceRef = useRef(missSource);
  const missRequest = useRef<AbortController | null>(null);
  const missSeq = useRef(0);
  function cancelMissRequest() {
    missSeq.current++;
    missRequest.current?.abort();
    missRequest.current = null;
  }
  function beginDetailRequest() {
    cancelMissRequest();
    packageRequest.current?.abort();
    packageRequest.current = null;
    return ++detailRequestSeqRef.current;
  }
  useEffect(() => () => {
    packageRequest.current?.abort();
    cancelMissRequest();
  }, []);
  const missScrollRef = useRef<HTMLDivElement | null>(null);
  const isInitialMountRef = useRef(true);
  const userTimeChangeRef = useRef(false);
  // 查询期间保留已生效的范围，暂停轮询，避免旧范围刷新干扰切换。
  const longRange = pendingRange?.long === true || activeRangeKey === "week" ||
    Date.parse(endTime) - Date.parse(startTime) > MAX_AUTO_REFRESH_MS;
  const autoRefreshEnabled = !pendingRange && refreshIntervalSec > 0 && activeRangeKey !== "custom" && !longRange;
  const resolveEngineRange = useCallback(
    () => resolveAutoRefreshRange(activeRangeKey, startTime, endTime),
    [activeRangeKey, startTime, endTime],
  );
  const missPageSize = detailFullscreen ? MISS_FULLSCREEN_PAGE_SIZE : MISS_PAGE_SIZE;
  const clampDetailPanelHeight = useCallback((h: number) => {
    const isMobile = window.innerWidth <= 768;
    const minHeight = isMobile ? Math.floor(window.innerHeight * 0.56) : 220;
    const maxHeight = isMobile
      ? Math.floor(window.innerHeight * 0.9)
      : Math.floor(window.innerHeight * 0.86);
    return Math.min(maxHeight, Math.max(minHeight, h));
  }, []);

  const triggerRefreshSpin = useCallback(() => {
    if (refreshSpinTimerRef.current !== null) {
      window.clearTimeout(refreshSpinTimerRef.current);
    }
    setRefreshSpin(true);
    refreshSpinTimerRef.current = window.setTimeout(() => {
      setRefreshSpin(false);
    }, 300);
  }, []);

  const isTimeSelectionPending = isRangePickerOpen || isTimeDraftDirty;
  const resetTimeDraft = useCallback(() => {
    setDraftStart(toDateFromIso(startTime));
    setDraftEnd(toDateFromIso(endTime));
    setIsTimeDraftDirty(false);
  }, [startTime, endTime]);

  async function loadSnapshot(start = startTime, end = endTime, ms = missSource, syncDetail = false, rangeKey?: TimeRangeKey) {
    const gen = beginTopology();
    const controller = new AbortController();
    snapshotRequest.current = controller;
    if (rangeKey) {
      setPendingRange({ key: rangeKey, long: Date.parse(end) - Date.parse(start) > MAX_AUTO_REFRESH_MS });
    }
    try {
      setError("");
      let data: LayerSnapshot;
      try {
        data = await fetchSnapshot(start, end, ms, controller.signal);
      } catch (err) {
        // 本地记住的数据源可能已从后端配置中移除，只在明确未配置时切换一次。
        if (!topologyAlive(gen)) return;
        if (!(err instanceof ApiError) || err.code !== "conf.not_found") throw err;
        const fallback = ms === "file" ? "vlog" : "file";
        data = await fetchSnapshot(start, end, fallback, controller.signal);
        if (!topologyAlive(gen)) return;
        selectMissSource(fallback);
      }
      if (!topologyAlive(gen)) return;
      setRefreshFailed(false);
      if (rangeKey) setActiveRangeKey(rangeKey);
      userTimeChangeRef.current = syncDetail;
      setSnapshot(data);
      setStartTime(start);
      setEndTime(end);
      setExpandedPackages(data.parses.map((parseItem) => parseItem.id));
      setExpandedGroups(data.sinks.map((group) => group.id));
    } catch (err) {
      if (!topologyAlive(gen)) return;
      if (rangeKey && snapshotRef.current) {
        // 过期请求已被 gen 拦截，只有最新的切换失败才提示。
        resetTimeDraft();
        const range = activeRangeKey === "custom"
          ? [startTime, endTime].map(value => new Date(value).toLocaleString()).join(" – ")
          : t(`monitor.quickRanges.${activeRangeKey}`);
        message.warning(t("monitor.error.rangeChangeFailed", { range }));
        return;
      }
      setRefreshFailed(true);
      setError((err as Error).message);
    } finally {
      endTopology(gen);
    }
  }

  async function refreshMetricsOnly() {
    const snap = snapshotRef.current;
    const load = pipelineLoad.current;
    if (!snap || load.topology || load.scope > 0) return;
    const gen = beginTopology();
    try {
      triggerRefreshSpin();
      const nextRange = resolveAutoRefreshRange(activeRangeKey, startTime, endTime);
      const nextStart = nextRange.start;
      const nextEnd = nextRange.end;
      // 查询完整拓扑，让上一轮没有流量的规则也能恢复显示。
      const data = await fetchMetrics(nextStart, nextEnd, undefined, undefined, missSource);
      if (!topologyAlive(gen)) return;

      const prevVer = snap.meta.layer_versions;
      const nextVer = data.layer_versions;
      if (
        prevVer.source_version !== nextVer.source_version ||
        prevVer.parse_version !== nextVer.parse_version ||
        prevVer.sink_version !== nextVer.sink_version
      ) {
        await loadSnapshot(nextStart, nextEnd);
        return;
      }

      setRefreshFailed(false);
      setSnapshot((prev) => prev && ({
        ...applyMetricsToSnapshot(prev, data.items),
        meta: { ...prev.meta, generated_at: data.generated_at, start_time: nextStart, end_time: nextEnd },
      }));
      setStartTime(nextStart);
      setEndTime(nextEnd);
    } catch {
      if (topologyAlive(gen)) setRefreshFailed(true);
    } finally {
      endTopology(gen);
    }
  }

  useEffect(() => {
    void loadSnapshot();
    return () => { invalidateTopology(); };
  }, []);

  // 默认打开 Parse 趋势图
  useEffect(() => {
    if (activeTab === "pipeline" && snapshot && !initialScopeOpened.current) {
      initialScopeOpened.current = true;
      void openParseScope();
    }
  }, [snapshot, activeTab]);

  useEffect(() => {
    let cancelled = false;
    async function loadVersion() {
      try {
        const data = await fetchVersion();
        if (!cancelled) {
          setAppVersion(data.version);
        }
      } catch {
        if (!cancelled) {
          setAppVersion("");
        }
      }
    }
    void loadVersion();
    return () => {
      cancelled = true;
    };
  }, []);

  useEffect(() => {
    if (!autoRefreshEnabled || isTimeSelectionPending || activeTab !== 'pipeline') return;
    const timer = setInterval(() => {
      void refreshMetricsOnly();
    }, refreshIntervalSec * 1000);
    return () => clearInterval(timer);
  }, [
    autoRefreshEnabled,
    activeRangeKey,
    refreshIntervalSec,
    isTimeSelectionPending,
    activeTab,
    missSource,
  ]);

  useEffect(() => {
    if (isTimeSelectionPending) return;
    resetTimeDraft();
  }, [resetTimeDraft, isTimeSelectionPending]);

  useEffect(() => {
    function onDocClick(event: MouseEvent) {
      const target = event.target;
      if (!(target instanceof Node) || !parseSearchRef.current?.contains(target)) {
        setParseSearchOpen(false);
      }
    }
    document.addEventListener("click", onDocClick);
    return () => document.removeEventListener("click", onDocClick);
  }, []);

  useEffect(() => {
    if (!sweepNode) return;
    const timer = setTimeout(() => setSweepNode(""), 1300);
    return () => clearTimeout(timer);
  }, [sweepNode]);

  useEffect(() => {
    const onResize = () => {
      setDetailPanelHeight((prev) => clampDetailPanelHeight(prev));
    };
    window.addEventListener("resize", onResize);
    return () => window.removeEventListener("resize", onResize);
  }, [clampDetailPanelHeight]);

  useEffect(() => {
    if (error) {
      message.error(error, 3);
    }
  }, [error, message]);

  useEffect(() => {
    return () => {
      if (refreshSpinTimerRef.current !== null) {
        window.clearTimeout(refreshSpinTimerRef.current);
      }
    };
  }, []);

  const detailChartPoints = useMemo(
    () =>
      detailTrendMetricMode === "count"
        ? (series?.log_count ?? [])
        : (series?.log_rate_eps ?? []),
    [detailTrendMetricMode, series?.log_count, series?.log_rate_eps],
  );
  const detailChartRange = useMemo(
    () => toChartRangeMs(detailStartTime, detailEndTime),
    [detailEndTime, detailStartTime],
  );
  const parseMultiSeries = useMemo(() => {
    const lines = (parseSeriesList ?? [])
      .filter((seriesItem) => {
        if (!snapshot || !scopeSeriesRequest) return true;
        if (scopeSeriesRequest.scope === "source") {
          return snapshot.sources.some((node) => node.id === seriesItem.node_id &&
            (sourceFilter === "withData" ? node.metrics.log_rate_eps > 0 : node.metrics.log_rate_eps === 0));
        }
        if (scopeSeriesRequest.scope === "sink") {
          return snapshot.sinks.some((group) => group.sinks.some((sinkItem) =>
            sinkItem.id === seriesItem.node_id &&
            (sinkFilter === "withData" ? sinkItem.metrics.log_rate_eps > 0 : sinkItem.metrics.log_rate_eps === 0)));
        }
        return true;
      })
      .map((seriesItem) => ({
        name: seriesItem.node_id,
        points:
          detailTrendMetricMode === "count"
            ? (seriesItem.log_count ?? [])
            : (seriesItem.log_rate_eps ?? []),
        color: (() => {
          const cached = scopeSeriesColorMapRef.current.get(seriesItem.node_id);
          if (cached) return cached;
          const palette = getPalette(theme);
          const color =
            palette[
            scopeSeriesColorCursorRef.current % palette.length
            ];
          scopeSeriesColorMapRef.current.set(seriesItem.node_id, color);
          scopeSeriesColorCursorRef.current += 1;
          return color;
        })(),
      }));
    // 接口返回顺序不稳定时，图例/曲线叠放顺序会跳，排序后刷新更稳。
    lines.sort((a, b) => a.name.localeCompare(b.name));
    return lines;
  }, [detailTrendMetricMode, parseSeriesList, scopeSeriesRequest, sinkFilter, snapshot, sourceFilter, theme]);
  const visibleParseMultiSeries = useMemo(
    () =>
      parseMultiSeries.filter(
        (line) => !hiddenScopeSeriesNames.includes(line.name),
      ),
    [parseMultiSeries, hiddenScopeSeriesNames],
  );
  const scopeChartRange = useMemo(
    () => toChartRangeMs(detailStartTime, detailEndTime),
    [detailEndTime, detailStartTime],
  );
  const isMissSelected = useMemo(
    () =>
      Boolean(snapshot && selectedNode && selectedNode === snapshot.miss.id),
    [snapshot, selectedNode],
  );
  const missHasData = useMemo(() => {
    if (!snapshot) return false;
    return (
      snapshot.miss.metrics.log_count > 0 ||
      snapshot.miss.metrics.log_rate_eps > 0
    );
  }, [snapshot]);
  const isSearching = useMemo(() => !!parseQuery.trim(), [parseQuery]);

  // 各层统一按当前统计窗口的速率判断活跃状态，累计数量不参与筛选。
  const filteredSources = useMemo(() => snapshot?.sources.filter((node) =>
    sourceFilter === "withData" ? node.metrics.log_rate_eps > 0 : node.metrics.log_rate_eps === 0,
  ) ?? [], [snapshot, sourceFilter]);
  const filteredSinks = useMemo(() => snapshot?.sinks.flatMap((group) => {
    const sinks = group.sinks.filter((sinkItem) =>
      sinkFilter === "withData" ? sinkItem.metrics.log_rate_eps > 0 : sinkItem.metrics.log_rate_eps === 0,
    );
    return sinks.length > 0 ? [{
      ...group,
      sinks,
      metrics: {
        ...group.metrics,
        log_rate_eps: sinks.reduce((total, sinkItem) => total + sinkItem.metrics.log_rate_eps, 0),
        log_count: sinks.reduce((total, sinkItem) => total + sinkItem.metrics.log_count, 0),
      },
    }] : [];
  }) ?? [], [snapshot, sinkFilter]);

  const filteredParses = useMemo(() => {
    if (!snapshot) return [];
    if (parseSearchTargetPkgIds) {
      const idSet = new Set(parseSearchTargetPkgIds);
      return snapshot.parses.filter((p) => idSet.has(p.id));
    }
    if (isSearching) {
      const terms = parseQuery.trim().toLowerCase().split(/\s*\/\s*/);
      return snapshot.parses.filter((p) => {
        if (terms.some((t) => p.package_name.toLowerCase().includes(t))) return true;
        return p.logs.some((l) => terms.some((t) => l.name.toLowerCase().includes(t)));
      });
    }
    return snapshot.parses.filter((p) => {
      if (parseFilter === "withData") return p.metrics.log_rate_eps > 0;
      if (parseFilter === "noData") return p.logs.some((l) => l.metrics.log_rate_eps === 0);
      return true;
    });
  }, [snapshot, parseFilter, parseQuery, isSearching, parseSearchTargetPkgIds]);

  const parsePages = useMemo(() => {
    const pages: (typeof filteredParses)[] = [];
    let cur: typeof filteredParses = [];
    let curCnt = 0;
    for (const pkg of filteredParses) {
      const cnt = (isSearching || parseSearchTargetPkgIds)
        ? pkg.logs.length
        : filterLogsByMode(pkg.logs, parseFilter).length;
      if (curCnt >= PARSE_PAGE_SIZE && cur.length > 0) {
        pages.push(cur);
        cur = [];
        curCnt = 0;
      }
      cur.push(pkg);
      curCnt += cnt;
    }
    if (cur.length > 0) pages.push(cur);
    return pages.length > 0 ? pages : [[]];
  }, [filteredParses, parseFilter, isSearching, parseSearchTargetPkgIds]);

  const parseTotalPages = parsePages.length;
  const parsePage = clampPage(requestedParsePage, parseTotalPages);
  useEffect(() => {
    if (parsePage !== requestedParsePage) setParsePage(parsePage);
  }, [parsePage, requestedParsePage]);
  const parsePageItems = parsePages[parsePage - 1] || [];

  const missPageItems = useMemo(() => {
    const offset = (missPage - 1) * missPageSize;
    return missLogs.slice(offset, offset + missPageSize);
  }, [missLogs, missPage, missPageSize]);
  const detailNodePillType = useMemo(() => {
    if (!selectedNode) return "generic";
    if (snapshot?.miss.id === selectedNode) return "miss";
    if (selectedNode === "__source__") return "source";
    if (selectedNode === "__parse__") return "parse";
    if (selectedNode === "__sink__") return "sink";
    if (detail?.node_type === "source") return "source";
    if (detail?.node_type === "parse") return "parse";
    if (detail?.node_type === "sink") return "sink";
    if (snapshot?.sources.some((node) => node.id === selectedNode)) return "source";
    if (
      snapshot?.parses.some(
        (parseItem) =>
          parseItem.id === selectedNode || parseItem.logs.some((log) => log.id === selectedNode),
      )
    )
      return "parse";
    if (
      snapshot?.sinks.some(
        (group) =>
          group.id === selectedNode || group.sinks.some((sink) => sink.id === selectedNode),
      )
    )
      return "sink";
    return "generic";
  }, [detail?.node_type, selectedNode, snapshot]);

  useEffect(() => {
    if (
      !selectedNode ||
      isMissSelected ||
      Boolean(parseSeriesList) ||
      !detailTrendAutoRefresh ||
      !autoRefreshEnabled ||
      isTimeSelectionPending ||
      drawerLoading ||
      activeTab !== 'pipeline'
    )
      return;
    const startMs = new Date(detailStartTime).getTime();
    const endMs = new Date(detailEndTime).getTime();
    if (
      !Number.isFinite(startMs) ||
      !Number.isFinite(endMs) ||
      startMs >= endMs ||
      endMs - startMs > MAX_AUTO_REFRESH_MS
    )
      return;
    const durationMs = endMs - startMs;
    const controller = new AbortController();
    let pending = false;

    const refreshSelectedNodeDetail = async () => {
      if (pending) return;
      pending = true;
      const seq = detailRequestSeqRef.current;
      const stale = () => controller.signal.aborted || seq !== detailRequestSeqRef.current;
      try {
        const nextEndMs = nowWithLagMs();
        const nextStart = new Date(nextEndMs - durationMs).toISOString();
        const nextEnd = new Date(nextEndMs).toISOString();
        // 即使一个接口先失败，也要等另一个结束后才能开启下一轮。
        const [detailResp, seriesResp] = await Promise.allSettled([
          fetchNodeDetail(selectedNode, nextStart, nextEnd, missSource, controller.signal),
          fetchNodeTimeSeries(
            selectedNode,
            nextStart,
            nextEnd,
            detailTrendMetricMode,
            undefined,
            controller.signal,
          ),
        ]);
        if (stale()) return;
        if (detailResp.status === "rejected") throw detailResp.reason;
        if (seriesResp.status === "rejected") throw seriesResp.reason;
        setDetail(detailResp.value.data);
        setSeries(seriesResp.value.data);
        setDetailStartTime(nextStart);
        setDetailEndTime(nextEnd);
        setDrawerError("");
      } catch (err) {
        if (stale()) return;
        setDrawerError((err as Error).message || t("monitor.error.nodeDetailFetchFailed"));
      } finally {
        pending = false;
      }
    };

    const timer = setInterval(() => {
      void refreshSelectedNodeDetail();
    }, refreshIntervalSec * 1000);
    return () => {
      controller.abort();
      clearInterval(timer);
    };
  }, [
    selectedNode,
    isMissSelected,
    detailTrendAutoRefresh,
    autoRefreshEnabled,
    isTimeSelectionPending,
    drawerLoading,
    detailStartTime,
    detailEndTime,
    refreshIntervalSec,
    detailTrendMetricMode,
    parseSeriesList,
    missSource,
    t,
    activeTab,
  ]);

  useEffect(() => {
    if (
      !selectedNode ||
      detailViewMode !== "scope" ||
      !scopeSeriesRequest ||
      parseSeriesList === null ||
      !detailTrendAutoRefresh ||
      !autoRefreshEnabled ||
      isTimeSelectionPending ||
      drawerLoading ||
      activeTab !== 'pipeline'
    )
      return;
    const startMs = new Date(detailStartTime).getTime();
    const endMs = new Date(detailEndTime).getTime();
    if (
      !Number.isFinite(startMs) ||
      !Number.isFinite(endMs) ||
      startMs >= endMs ||
      endMs - startMs > MAX_AUTO_REFRESH_MS
    )
      return;
    const durationMs = endMs - startMs;
    let cancelled = false;

    let retry: number | undefined;
    const refreshScopeTimeseries = async () => {
      const load = pipelineLoad.current;
      if (load.scope > 0 || retry !== undefined) return;
      // 两个定时器可能同时到期。错开执行，避免趋势图每轮都被跳过。
      if (load.topology) {
        retry = window.setTimeout(() => {
          retry = undefined;
          if (!cancelled) void refreshScopeTimeseries();
        }, 250);
        return;
      }
      const seq = detailRequestSeqRef.current;
      load.scope += 1;
      try {
        const filter = parseFilterRef.current;
        const nextEndMs = nowWithLagMs();
        const nextStart = new Date(nextEndMs - durationMs).toISOString();
        const nextEnd = new Date(nextEndMs).toISOString();
        let timeseriesResp;
        if (scopeModeRef.current === "package") {
          const pkgFilters = filteredParses.map((pkg) => ({
            packageName: pkg.package_name,
            ruleNames: filterLogsByMode(pkg.logs, filter).map((log) => log.name),
          }));
          packageRequest.current = new AbortController();
          timeseriesResp = await fetchPackagesTimeSeries(
            nextStart,
            nextEnd,
            detailTrendMetricMode,
            undefined,
            pkgFilters,
            packageRequest.current.signal,
          );
        } else {
          const req = scopeSeriesRequest;
          const logNodeIds = req.scope === "parse" && req.packageName
            ? selectedRuleNames(snapshotRef.current, req.packageName, filter)
            : undefined;
          timeseriesResp = await fetchParseTimeSeries(
            scopeSeriesRequest.scope,
            nextStart,
            nextEnd,
            detailTrendMetricMode,
            undefined,
            scopeSeriesRequest.packageName,
            scopeSeriesRequest.sinkGroup,
            logNodeIds,
          );
        }
        if (cancelled || seq !== detailRequestSeqRef.current) return;
        setParseSeriesList(timeseriesResp.data ?? []);
        setDetailStartTime(nextStart);
        setDetailEndTime(nextEnd);
        setDrawerError("");
      } catch (err) {
        if (cancelled || seq !== detailRequestSeqRef.current) return;
        setDrawerError((err as Error).message || t("monitor.error.scopeTimeseriesFetchFailed"));
      } finally {
        pipelineLoad.current.scope -= 1;
      }
    };

    const timer = setInterval(() => {
      void refreshScopeTimeseries();
    }, refreshIntervalSec * 1000);
    return () => {
      cancelled = true;
      window.clearTimeout(retry);
      clearInterval(timer);
    };
  }, [
    selectedNode,
    detailViewMode,
    scopeSeriesRequest,
    parseSeriesList,
    detailTrendAutoRefresh,
    autoRefreshEnabled,
    isTimeSelectionPending,
    drawerLoading,
    detailStartTime,
    detailEndTime,
    refreshIntervalSec,
    detailTrendMetricMode,
    t,
    activeTab,
  ]);

  const parseSearchGroups = useMemo(() => {
    if (!snapshot) return [];
    const q = parseQuery.trim().toLowerCase();
    if (!q) return [];
    return snapshot.parses
      .map((parseItem) => {
        const pkgMatched = parseItem.package_name.toLowerCase().includes(q);
        const logsMatched = parseItem.logs.filter((logItem) =>
          logItem.name.toLowerCase().includes(q),
        );
        if (!pkgMatched && logsMatched.length === 0) return null;
        return { pkg: parseItem, logsMatched };
      })
      .filter(Boolean) as Array<{
        pkg: LayerSnapshot["parses"][number];
        logsMatched: LayerSnapshot["parses"][number]["logs"];
      }>;
  }, [snapshot, parseQuery]);

  const parseSearchFlatItems = useMemo(() => {
    const list: ParseSearchItem[] = [];
    parseSearchGroups.forEach((group) => {
      list.push({
        key: `pkg:${group.pkg.id}`,
        type: "package",
        packageId: group.pkg.id,
        packageName: group.pkg.package_name,
        label: `${group.pkg.package_name} package ${group.logsMatched.length ? `(${group.logsMatched.length})` : ""}`,
      });
      group.logsMatched.forEach((logItem) => {
        list.push({
          key: `log:${logItem.id}`,
          type: "log",
          packageId: group.pkg.id,
          packageName: group.pkg.package_name,
          logId: logItem.id,
          logName: logItem.name,
          label: `${group.pkg.package_name} log_type ${logItem.name}`,
        });
      });
    });
    return list;
  }, [parseSearchGroups]);

  useEffect(() => {
    setParseSearchActiveIndex(0);
  }, [parseQuery, parseSearchOpen]);

  // 过滤切换或 parse lane 可见节点变化时，scope 趋势图同步刷新
  const packageFilters = useMemo(() => filteredParses.map((pkg) => ({
    packageName: pkg.package_name,
    ruleNames: filterLogsByMode(pkg.logs, parseFilter).map((log) => log.name),
  })), [filteredParses, parseFilter]);
  const filteredScopeSignature = useMemo(() => packageSignature(packageFilters), [packageFilters]);
  const requestedRules = useRef<string | undefined>(undefined);
  const previousQuery = useRef(parseQuery);
  const runPackageSearch = useEffectEvent((seq: number) => {
    // 输入期间若已点击节点、切换指标或关闭抽屉，不再覆盖新的操作。
    if (seq !== detailRequestSeqRef.current || scopeModeRef.current !== "package") return;
    void openParseScope(false);
  });
  useEffect(() => {
    const typing = previousQuery.current !== parseQuery && Boolean(parseQuery.trim());
    previousQuery.current = parseQuery;
    if (activeTab !== "pipeline" || userTimeChangeRef.current || !snapshot || detailViewMode !== "scope") return;
    if (scopeModeRef.current === "package") {
      if (requestedRules.current === filteredScopeSignature) return;
      if (typing) {
        const seq = detailRequestSeqRef.current;
        const timer = window.setTimeout(() => runPackageSearch(seq), 300);
        return () => window.clearTimeout(timer);
      }
      void openParseScope(false);
    } else if (scopeSeriesRequest?.scope === "parse" && scopeSeriesRequest.packageName) {
      const rules = selectedRuleNames(snapshot, scopeSeriesRequest.packageName, parseFilter);
      if (requestedRules.current === JSON.stringify(rules)) return;
      void openParseTimeseries("parse", selectedNode, detailNodePill ?? "", scopeSeriesRequest.packageName, undefined, false);
    }
  }, [filteredScopeSignature, parseQuery, parseFilter, activeTab]);

  useEffect(() => {
    scopeSeriesColorMapRef.current.clear();
    scopeSeriesColorCursorRef.current = 0;
  }, [theme]);

  useEffect(() => {
    setHiddenScopeSeriesNames((prev) =>
      prev.filter((name) => parseMultiSeries.some((line) => line.name === name)),
    );
  }, [parseMultiSeries]);

  const resolveNodePillById = useCallback(
    (nodeId: string) => {
      if (!snapshot) return normalizeNodePill(nodeId);
      if (snapshot.miss.id === nodeId) {
        return normalizeNodePill(snapshot.miss.name);
      }
      const sourceNode = snapshot.sources.find((node) => node.id === nodeId);
      if (sourceNode) return normalizeNodePill(sourceNode.name);
      const parseNode = snapshot.parses.find((parseItem) => parseItem.id === nodeId);
      if (parseNode) return normalizeNodePill(parseNode.package_name);
      for (const parse of snapshot.parses) {
        const logNode = parse.logs.find((logItem) => logItem.id === nodeId);
        if (logNode) return normalizeNodePill(logNode.name);
      }
      const sinkGroup = snapshot.sinks.find((group) => group.id === nodeId);
      if (sinkGroup) return normalizeNodePill(sinkGroup.sink_group);
      for (const group of snapshot.sinks) {
        const sinkNode = group.sinks.find((sinkItem) => sinkItem.id === nodeId);
        if (sinkNode) return normalizeNodePill(sinkNode.sink_name);
      }
      return normalizeNodePill(nodeId);
    },
    [normalizeNodePill, snapshot],
  );

  useEffect(() => {
    if (!selectedNode || !detailNodePill) return;
    setDetailNodePill(resolveNodePillById(selectedNode));
  }, [detailNodePill, resolveNodePillById, selectedNode]);

  useEffect(() => {
    function onKey(e: KeyboardEvent) {
      if (e.key === "Escape" && detailFullscreen) {
        setDetailFullscreen(false);
      }
    }
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [detailFullscreen]);

  useEffect(() => {
    setMissPage((prev) => {
      const maxPage = Math.max(1, Math.ceil(missLogs.length / missPageSize));
      return Math.min(prev, maxPage);
    });
  }, [missLogs.length, missPageSize]);

  function nodeClass(
    base: string,
    nodeId: string,
    _type: Exclude<LegendType, null>,
  ) {
    const classes = [base];
    if (selectedNode === nodeId) classes.push("selected");
    if (hoveredNode === nodeId) classes.push("active");
    if (sweepNode === nodeId) classes.push("sweep");
    return classes.join(" ");
  }

  async function loadMissedLogs(resetPage = true, ms = missSource) {
    if (ms !== missSourceRef.current) return false;
    cancelMissRequest();
    const seq = missSeq.current;
    const controller = new AbortController();
    missRequest.current = controller;
    const current = () => seq === missSeq.current && ms === missSourceRef.current;
    try {
      setMissLogsLoading(true);
      setMissLogsError("");
      const data = await fetchMissedLogs(ms, controller.signal);
      if (!current()) return false;
      setMissLogs(data.items);
      setMissTotal(data.total ?? data.items.length);
      setSnapshot((prev) =>
        prev
          ? {
              ...prev,
              miss: {
                ...prev.miss,
                metrics: { ...prev.miss.metrics, log_count: data.total ?? data.items.length },
              },
            }
          : prev,
      );
      if (resetPage) {
        setMissPage(1);
      } else {
        setMissPage((prev) => {
          const maxPage = Math.max(1, Math.ceil(data.items.length / missPageSize));
          return Math.min(prev, maxPage);
        });
      }
      return true;
    } catch (err) {
      if (!current()) return false;
      setMissLogs([]);
      setMissTotal(0);
      setMissLogsError((err as Error).message || t("monitor.error.missedLogsFetchFailed"));
      return false;
    } finally {
      if (current()) {
        missRequest.current = null;
        setMissLogsLoading(false);
      }
    }
  }

  // 切换和后端配置回退共用入口，旧来源的日志不能继续显示或覆盖新数据。
  function selectMissSource(val: "vlog" | "file") {
    cancelMissRequest();
    missSourceRef.current = val;
    setMissSource(val);
    localStorage.setItem("missSource", val);
    setMissLogs([]);
    setMissTotal(0);
    setMissLogsError("");
    if (isMissSelected) void loadMissedLogs(true, val);
  }

  async function handleMissSourceChange(val: "vlog" | "file") {
    selectMissSource(val);
    await loadSnapshot(startTime, endTime, val);
  }

  async function onExportMissed() {
    if (!isMissSelected) return;
    try {
      setMissExporting(true);
      const resp = await exportMissedLogs(missSource);
      const blob = await resp.blob();
      const contentDisposition = resp.headers.get("content-disposition") || "";
      const matched = contentDisposition.match(/filename="([^"]+)"/i);
      const filename = matched?.[1] || `miss-${Date.now()}.csv`;
      const url = URL.createObjectURL(blob);
      const a = document.createElement("a");
      a.href = url;
      a.download = filename;
      a.dispatchEvent(
        new MouseEvent("click", {
          bubbles: false,
          cancelable: true,
          view: window,
        }),
      );
      URL.revokeObjectURL(url);
    } catch (err) {
      if (missSourceRef.current === missSource) {
        setMissLogsError((err as Error).message || t("monitor.error.missedLogsExportFailed"));
      }
    } finally {
      setMissExporting(false);
    }
  }

  function onClearMissed() {
    modal.confirm({
      title: t("monitor.miss.clearConfirm"),
      okText: t("common.confirm"),
      cancelText: t("common.cancel"),
      okButtonProps: { danger: true },
      onOk: async () => {
        try {
          const detailSeq = detailRequestSeqRef.current;
          setMissClearing(true);
          await clearMissedLogs(missSource);
          message.success(t("monitor.miss.clearSuccess"));
          if (missSourceRef.current !== missSource || detailSeq !== detailRequestSeqRef.current) return;
          const seq = missSeq.current;
          await loadSnapshot();
          if (isMissSelected && seq === missSeq.current) {
            await loadMissedLogs(true);
          }
        } catch (err) {
          message.error((err as Error).message || t("monitor.miss.clearFailed"));
        } finally {
          setMissClearing(false);
        }
      },
    });
  }

  function onMissPageChange(page: number) {
    setMissPage(page);
    missScrollRef.current?.scrollTo({ top: 0, behavior: "auto" });
  }

  async function openDetail(nodeId: string, showLoading = true) {
    return openDetailWithMetricMode(nodeId, detailTrendMetricMode, showLoading);
  }

  async function openDetailWithMetricMode(
    nodeId: string,
    metricMode: DetailTrendMetricMode,
    showLoading = true,
  ): Promise<boolean> {
    const seq = beginDetailRequest();
    setDetailViewMode("node");
    setDetailNodePill(resolveNodePillById(nodeId));
    setHiddenScopeSeriesNames([]);
    setScopeSeriesRequest(null);
    setParseSeriesList(null);
    const missNodeId = snapshot?.miss.id ?? "";
    const isMissNode = nodeId === missNodeId;
    const detailRange = resolveTimeRange(startTime, endTime || nowWithLagIso());
    setSelectedNode(nodeId);
    setDetailStartTime(detailRange.start);
    setDetailEndTime(detailRange.end);
    if (showLoading) setDrawerLoading(true);
    setDrawerError("");
    setMissLogs([]);
    setMissTotal(0);
    setMissLogsError("");
    setMissLogsLoading(false);
    try {
      const detailPromise = fetchNodeDetail(
        nodeId,
        detailRange.start,
        detailRange.end,
        missSource,
      );
      const seriesPromise = fetchNodeTimeSeries(
        nodeId,
        detailRange.start,
        detailRange.end,
        metricMode,
      );
      const [detailResp, seriesResp] = await Promise.all([
        detailPromise,
        seriesPromise,
        isMissNode ? loadMissedLogs(true) : undefined,
      ]);
      if (detailRequestSeqRef.current !== seq) return false;
      setDetail(detailResp.data);
      setDetailNodePill(normalizeNodePill(detailResp.data.name));
      setSeries(seriesResp.data);
      return true;
    } catch (err) {
      if (detailRequestSeqRef.current !== seq) return false;
      setDrawerError((err as Error).message || t("monitor.error.nodeDetailFetchFailed"));
      return false;
    } finally {
      if (detailRequestSeqRef.current !== seq) return false;
      setDrawerLoading(false);
    }
  }

  async function openParseTimeseries(
    scope: "parse" | "source" | "sink",
    selectedId: string,
    pillName: string,
    packageName?: string,
    sinkGroup?: string,
    showLoading = true,
  ) {
    return openParseTimeseriesWithMetricMode(
      detailTrendMetricMode,
      scope,
      selectedId,
      pillName,
      packageName,
      sinkGroup,
      showLoading,
    );
  }

  async function openParseTimeseriesWithMetricMode(
    metricMode: DetailTrendMetricMode,
    scope: "parse" | "source" | "sink",
    selectedId: string,
    pillName: string,
    packageName?: string,
    sinkGroup?: string,
    showLoading = true,
  ): Promise<boolean> {
    const seq = beginDetailRequest();
    pipelineLoad.current.scope += 1;
    scopeModeRef.current = "log";
    setDetailViewMode("scope");
    setDetailNodePill(normalizeNodePill(pillName));
    setHiddenScopeSeriesNames([]);
    setScopeSeriesRequest({ scope, packageName, sinkGroup });
    const range = resolveTimeRange(startTime, endTime || nowWithLagIso());
    setSelectedNode(selectedId);
    setDetailStartTime(range.start);
    setDetailEndTime(range.end);
    if (showLoading) setDrawerLoading(true);
    setDrawerError("");
    try {
      const logNodeIds = scope === "parse" && packageName
        ? selectedRuleNames(snapshot, packageName, parseFilter)
        : undefined;
      requestedRules.current = JSON.stringify(logNodeIds);
      const timeseriesResp = await fetchParseTimeSeries(
        scope,
        range.start,
        range.end,
        metricMode,
        undefined,
        packageName,
        sinkGroup,
        logNodeIds,
      );
      if (detailRequestSeqRef.current !== seq) return false;
      setParseSeriesList(timeseriesResp.data ?? []);
      return true;
    } catch (err) {
      if (detailRequestSeqRef.current !== seq) return false;
      setDrawerError((err as Error).message || t("monitor.error.parseTimeseriesFetchFailed"));
      return false;
    } finally {
      pipelineLoad.current.scope -= 1;
      if (detailRequestSeqRef.current !== seq) return false;
      setDrawerLoading(false);
    }
  }

  async function openParseScope(showLoading = true) {
    return openParseScopeWithMetricMode(detailTrendMetricMode, showLoading);
  }

  async function openParseScopeWithMetricMode(
    metricMode: DetailTrendMetricMode,
    showLoading = true,
  ): Promise<boolean> {
    const seq = beginDetailRequest();
    pipelineLoad.current.scope += 1;
    scopeModeRef.current = "package";
    setDetailViewMode("scope");
    setDetailNodePill(normalizeNodePill("__parse__"));
    setHiddenScopeSeriesNames([]);
    setScopeSeriesRequest({ scope: "parse" });
    const range = resolveTimeRange(startTime, endTime || nowWithLagIso());
    setSelectedNode("__parse__");
    setDetailStartTime(range.start);
    setDetailEndTime(range.end);
    if (showLoading) setDrawerLoading(true);
    setDrawerError("");
    requestedRules.current = filteredScopeSignature;
    const controller = new AbortController();
    packageRequest.current = controller;
    try {
      if (packageFilters.length === 0) {
        setParseSeriesList([]);
        return true;
      } else {
        const timeseriesResp = await fetchPackagesTimeSeries(
          range.start,
          range.end,
          metricMode,
          undefined,
          packageFilters,
          controller.signal,
        );
        if (controller.signal.aborted || detailRequestSeqRef.current !== seq) return false;
        setParseSeriesList(timeseriesResp.data ?? []);
        return true;
      }
    } catch (err) {
      if (controller.signal.aborted || detailRequestSeqRef.current !== seq) return false;
      setDrawerError((err as Error).message || t("monitor.error.parseTimeseriesFetchFailed"));
      return false;
    } finally {
      if (packageRequest.current === controller) packageRequest.current = null;
      pipelineLoad.current.scope -= 1;
      if (detailRequestSeqRef.current !== seq) return false;
      setDrawerLoading(false);
    }
  }

  async function switchDetailTrendMetricMode(nextMode: DetailTrendMetricMode) {
    if (nextMode === detailTrendMetricMode) return;
    if (!selectedNode) {
      setDetailTrendMetricMode(nextMode);
      return;
    }
    if (detailViewMode === "node") {
      const ok = await openDetailWithMetricMode(selectedNode, nextMode, false);
      if (ok) setDetailTrendMetricMode(nextMode);
      return;
    }
    if (detailViewMode === "scope" && scopeSeriesRequest) {
      if (scopeModeRef.current === "package") {
        const ok = await openParseScopeWithMetricMode(nextMode, false);
        if (ok) setDetailTrendMetricMode(nextMode);
        return;
      }
      const ok = await openParseTimeseriesWithMetricMode(
        nextMode,
        scopeSeriesRequest.scope,
        selectedNode,
        detailNodePill || selectedNode,
        scopeSeriesRequest.packageName,
        scopeSeriesRequest.sinkGroup,
        false,
      );
      if (ok) setDetailTrendMetricMode(nextMode);
    }
  }

  // 用户主动修改时间范围时，同步刷新详情面板趋势图
  useEffect(() => {
    if (isInitialMountRef.current) {
      isInitialMountRef.current = false;
      return;
    }
    const isUserChange = userTimeChangeRef.current;
    userTimeChangeRef.current = false;
    if (!selectedNode || !isUserChange || activeTab !== "pipeline") return;
    if (detailViewMode === "node") {
      void openDetail(selectedNode, false);
    } else if (detailViewMode === "scope") {
      if (scopeModeRef.current === "package") {
        void openParseScope(false);
      } else if (scopeModeRef.current === "log" && scopeSeriesRequest) {
        void openParseTimeseries(
          scopeSeriesRequest.scope,
          selectedNode,
          detailNodePill ?? "",
          scopeSeriesRequest.packageName,
          scopeSeriesRequest.sinkGroup,
          false,
        );
      }
    }
  }, [startTime, endTime, snapshot]);

  function togglePackage(pkgId: string) {
    setExpandedPackages((prev) =>
      prev.includes(pkgId)
        ? prev.filter((id) => id !== pkgId)
        : [...prev, pkgId],
    );
  }

  function toggleGroup(groupId: string) {
    setExpandedGroups((prev) =>
      prev.includes(groupId)
        ? prev.filter((id) => id !== groupId)
        : [...prev, groupId],
    );
  }

  async function applyTimeRange(nextStart: string, nextEnd: string, key: TimeRangeKey) {
    if (new Date(nextStart).getTime() >= new Date(nextEnd).getTime()) {
      setError(t("monitor.error.invalidTimeRange"));
      resetTimeDraft();
      return;
    }
    setError("");
    setIsTimeDraftDirty(false);
    setIsRangePickerOpen(false);
    if (activeTab === "engine") {
      engineRangeChanged.current = true;
      setActiveRangeKey(key);
      setStartTime(nextStart);
      setEndTime(nextEnd);
    } else {
      // 快照成功后再提交时间范围，避免包趋势与快照同时扫描整周数据。
      await loadSnapshot(nextStart, nextEnd, missSource, true, key);
    }
  }

  async function onPickRange(key: QuickRangeKey) {
    const range = buildQuickRange(key);
    if (!range) return;
    await applyTimeRange(range.start, range.end, key);
  }

  async function onApplyTime(dates?: [Dayjs | null, Dayjs | null]) {
    const effectiveStart = dates?.[0]?.toDate() ?? draftStart;
    const effectiveEnd = dates?.[1]?.toDate() ?? draftEnd;
    if (!effectiveStart || !effectiveEnd) {
      setError(t("monitor.error.invalidTimeFormat"));
      return;
    }
    const nextStart = effectiveStart.toISOString();
    const nextEnd = effectiveEnd.toISOString();
    await applyTimeRange(nextStart, nextEnd, "custom");
  }

  function onAbsoluteRangeOpenChange(open: boolean) {
    setIsRangePickerOpen(open);
    if (open) {
      resetTimeDraft();
    }
  }

  function onRefreshIntervalChange(raw: string) {
    if (raw === "") {
      setRefreshIntervalInput("");
      return;
    }
    if (!/^\d+$/.test(raw)) return;
    setRefreshIntervalInput(raw);
    const parsed = Number.parseInt(raw, 10);
    if (!Number.isNaN(parsed)) {
      setRefreshIntervalSec(Math.max(0, parsed));
    }
  }

  function commitRefreshIntervalInput() {
    const parsed = Number.parseInt(refreshIntervalInput, 10);
    const normalized = Number.isNaN(parsed) ? 0 : Math.max(0, parsed);
    setRefreshIntervalSec(normalized);
    setRefreshIntervalInput(String(normalized));
  }

  function onRefreshIntervalKeyDown(event: React.KeyboardEvent<HTMLInputElement>) {
    if (event.key !== "Enter") return;
    commitRefreshIntervalInput();
    event.currentTarget.blur();
  }

  async function onSelectParsePackage(packageId: string, packageName: string) {
    setParsePage(1);
    setParseQuery(packageName);
    setParseSearchOpen(false);
    setParseSearchTargetPkgIds([packageId]);
    await openParseTimeseries(
      "parse",
      packageId,
      packageName,
      packageName,
    );
  }

  async function onSelectParseLog(
    packageId: string,
    logId: string,
    packageName: string,
    logName: string,
  ) {
    setParsePage(1);
    setParseQuery(`${packageName} / ${logName}`);
    setParseSearchOpen(false);
    setParseSearchTargetPkgIds([packageId]);
    await openDetail(logId);
  }

  async function onSelectParseItem(item: ParseSearchItem) {
    if (item.type === "package") {
      await onSelectParsePackage(item.packageId, item.packageName);
      return;
    }
    await onSelectParseLog(
      item.packageId,
      item.logId,
      item.packageName,
      item.logName,
    );
  }

  async function onParseSearchKeyDown(
    event: React.KeyboardEvent<HTMLInputElement>,
  ) {
    if (!parseSearchOpen || !parseQuery.trim()) return;
    if (parseSearchFlatItems.length === 0) {
      if (event.key === "Escape") {
        setParseSearchOpen(false);
        event.preventDefault();
      }
      return;
    }
    if (event.key === "ArrowDown") {
      event.preventDefault();
      setParseSearchActiveIndex(
        (prev) => (prev + 1) % parseSearchFlatItems.length,
      );
      return;
    }
    if (event.key === "ArrowUp") {
      event.preventDefault();
      setParseSearchActiveIndex(
        (prev) =>
          (prev - 1 + parseSearchFlatItems.length) %
          parseSearchFlatItems.length,
      );
      return;
    }
    if (event.key === "Enter") {
      event.preventDefault();
      const item = parseSearchFlatItems[parseSearchActiveIndex];
      if (item) await onSelectParseItem(item);
      return;
    }
    if (event.key === "Escape") {
      event.preventDefault();
      setParseSearchOpen(false);
    }
  }

  function onDetailPanelResizeMove(event: PointerEvent) {
    const state = resizeStateRef.current;
    if (!state) return;
    const delta = state.startY - event.clientY;
    setDetailPanelHeight(clampDetailPanelHeight(state.startHeight + delta));
  }

  function onDetailPanelResizeEnd() {
    resizeStateRef.current = null;
    window.removeEventListener("pointermove", onDetailPanelResizeMove);
    window.removeEventListener("pointerup", onDetailPanelResizeEnd);
  }

  function onDetailPanelResizeStart(event: React.PointerEvent<HTMLDivElement>) {
    if (event.button !== 0) return;
    event.preventDefault();
    resizeStateRef.current = {
      startY: event.clientY,
      startHeight: detailPanelHeight,
    };
    window.addEventListener("pointermove", onDetailPanelResizeMove);
    window.addEventListener("pointerup", onDetailPanelResizeEnd);
  }

  return (
    <div
      className="app"
      id="app"
      style={(selectedNode && activeTab === 'pipeline')
          ? { position: 'relative', paddingBottom: `${detailPanelHeight + 22}px` }
          : { position: 'relative' }
      }
    >
      <div className="title-wrap">
        <div className="title-head">
          <div className="title-logo-shell" aria-hidden="true">
            <img
              className="title-logo"
              src={logoUrl}
              alt={t("monitor.appLogoAlt")}
            />
          </div>
          <div className="title-brand">
            <div className="title-row">
              <div className="title">Monitor</div>
              {appVersion ? (
                <span className="title-version-inline" aria-label={t("monitor.versionAria", { version: appVersion })}>
                  <span className="title-version-inline-text">v{appVersion}</span>
                </span>
              ) : null}
            </div>
          </div>
          <Tabs
            activeKey={activeTab}
            onChange={(k) => {
              setActiveTab(k as 'pipeline' | 'engine');
              if (k === "engine") {
                setPendingRange(null);
                invalidateTopology();
              } else if (engineRangeChanged.current || !snapshotRef.current) {
                engineRangeChanged.current = false;
                void loadSnapshot(startTime, endTime, missSource, true);
              }
            }}
            className="wf-tabs"
            tabBarStyle={{ marginBottom: 0 }}
            items={[
              { key: 'pipeline', label: 'wparse' },
              { key: 'engine', label: 'wfusion' },
            ]}
          />
        </div>
        <div className="toolbar-right">
          <div className="wd-quick-inline">
            {QUICK_RANGES.map((range) => (
              <Button
                key={range.key}
                size="small"
                loading={pendingRange?.key === range.key}
                type={activeRangeKey === range.key ? "primary" : "default"}
                onClick={() => void onPickRange(range.key)}
              >
                {t(`monitor.quickRanges.${range.key}`)}
              </Button>
            ))}
          </div>
          <RangePicker
            className={`wd-ant-range wd-time-range-direct ${activeRangeKey === "custom" ? "active" : ""}`}
            classNames={{ popup: { root: "wd-ant-range-popup" } }}
            getPopupContainer={(node) => node.parentElement ?? document.body}
            open={isRangePickerOpen}
            onOpenChange={onAbsoluteRangeOpenChange}
            value={[
              draftStart ? dayjs(draftStart) : null,
              draftEnd ? dayjs(draftEnd) : null,
            ]}
            onChange={(dates: null | [Dayjs | null, Dayjs | null]) => {
              const nextStart = dates?.[0]?.toDate() ?? null;
              const nextEnd = dates?.[1]?.toDate() ?? null;
              const appliedStartMs = new Date(startTime).getTime();
              const appliedEndMs = new Date(endTime).getTime();
              setDraftStart(nextStart);
              setDraftEnd(nextEnd);
              setIsTimeDraftDirty(
                !nextStart ||
                  !nextEnd ||
                  nextStart.getTime() !== appliedStartMs ||
                  nextEnd.getTime() !== appliedEndMs,
              );
            }}
            showTime={{ format: "HH:mm:ss", minuteStep: 1, secondStep: 1 }}
            format="YYYY-MM-DD HH:mm:ss"
            allowClear={false}
            separator="→"
            suffixIcon={<CalendarRange size={14} />}
            placeholder={[t("monitor.toolbar.startTime"), t("monitor.toolbar.endTime")]}
            onOk={(dates) => void onApplyTime(dates as [Dayjs | null, Dayjs | null])}
          />
          <span
            className={`wd-chip wd-refresh-chip${longRange ? " is-paused" : ""}`}
            title={longRange ? t("monitor.toolbar.longRangePaused") : undefined}
          >
            <span className="wd-time-field-label">{t("monitor.toolbar.autoRefresh")}</span>
            <span
              className={`refresh-live-dot ${autoRefreshEnabled ? "on" : "off"} ${autoRefreshEnabled && refreshSpin ? "spin" : ""}`}
              aria-hidden="true"
            />
            <InputNumber
              size="small"
              className="refresh-interval-input"
              disabled={longRange}
              min={0}
              value={Number(refreshIntervalInput)}
              onChange={(value) => onRefreshIntervalChange(String(value ?? 0))}
              onBlur={commitRefreshIntervalInput}
              onKeyDown={onRefreshIntervalKeyDown}
              style={{ width: 72 }}
            />
            <span className="wd-refresh-unit">{t("monitor.toolbar.secondsShort")}</span>
          </span>
          {activeTab === "pipeline" && refreshFailed && snapshot && (
            <span role="status">
              {t("monitor.error.refreshFailed", { time: new Date(snapshot.meta.generated_at).toLocaleString() })}
            </span>
          )}
          <LanguageSwitcher />
          <ThemeSwitcher />
        </div>
      </div>

      <div style={{
        position: activeTab === 'engine' ? 'static' : 'absolute',
        visibility: activeTab === 'engine' ? 'visible' : 'hidden',
        ...(activeTab === 'engine' ? { flex: 1, overflowY: 'auto' as const, minHeight: 0 } : { inset: 0 }),
      }}>
        <Activity mode={activeTab === 'engine' ? 'visible' : 'hidden'}>
          <Suspense fallback={<div style={{ padding: 24, color: 'var(--text-dim)' }}>加载中...</div>}>
            <div style={{ flex: 1, overflowY: 'auto', minHeight: 0 }}>
              <WfMonitor resolveRange={resolveEngineRange} refreshIntervalSec={autoRefreshEnabled ? refreshIntervalSec : 0} />
            </div>
          </Suspense>
        </Activity>
      </div>
      {activeTab !== 'engine' && (
      <>
      <div className="canvas" id="canvas">
        {!snapshot && (
          <div className="loading-skeleton" aria-hidden="true">
            {[0, 1, 2].map((lane) => (
              <section key={lane} className="skeleton-lane">
                <div className="skeleton-title shimmer" />
                <div className="skeleton-card shimmer" />
                <div className="skeleton-card shimmer" />
                <div className="skeleton-card shimmer" />
              </section>
            ))}
          </div>
        )}

        {snapshot && (
          <div className="columns">
            <section className="lane">
              <div className="lane-head">
                <div className="filter-toggle" style={{ display: "flex", alignItems: "center", gap: 8 }}>
                <div
                  className={`lane-title lane-title-clickable lane-title--with-icon ${selectedNode === "__source__" ? "selected" : ""}`}
                  onClick={() =>
                    void openParseTimeseries(
                      "source",
                      "__source__",
                      "__source__",
                    )
                  }
                >
                  <span className="lane-title__label">
                    <Database className="lane-title__icon" size={14} strokeWidth={2.1} aria-hidden="true" />
                    <span>{t("monitor.layer.source")}</span>
                  </span>
                  <span className="lane-count">{filteredSources.length}</span>
                </div>
                <Button size="small" type={sourceFilter === "withData" ? "primary" : "default"} onClick={() => setSourceFilter("withData")}>{t("monitor.parse.active")}</Button>
                <Button size="small" type={sourceFilter === "noData" ? "primary" : "default"} onClick={() => setSourceFilter("noData")}>{t("monitor.parse.silent")}</Button>
                </div>
              </div>
              <div className="lane-scroll">
                {filteredSources.map((node) => (
                  <article
                    key={node.id}
                    className={nodeClass("node node--source", node.id, "source")}
                    onMouseEnter={() => { setHoveredNode(node.id); setSweepNode(node.id); }}
                    onMouseLeave={() => { setHoveredNode(""); setSweepNode(""); }}
                    onClick={() => void openDetail(node.id)}
                  >
                    <div className="node__title node__title--with-icon">
                      <RadioTower className="node__title-icon" size={15} strokeWidth={2.1} aria-hidden="true" />
                      <span>{node.name}</span>
                    </div>
                    <div className="metric-badges">
                      <span className="metric-badge">{t("monitor.metric.rate")} {fmtRate(node.metrics.log_rate_eps)}</span>
                      <span className="metric-badge">{t("monitor.metric.count")} {fmtCount(node.metrics.log_count)}</span>
                    </div>
                  </article>
                ))}
              </div>
            </section>

            <section className="lane">
              <div className="lane-head">
                <div className="filter-toggle" style={{ display: "flex", alignItems: "center", gap: 8 }}>
                  <div
                    className={`lane-title lane-title-clickable lane-title--with-icon lane-title--parse ${selectedNode === "__parse__" ? "selected" : ""}`}
                    onClick={() => void openParseScope()}
                  >
                    <span className="lane-title__label">
                      <CodeXml className="lane-title__icon lane-title__icon--parse" size={16} strokeWidth={2.1} aria-hidden="true" />
                      <span>Parse</span>
                    </span>
                  </div>
                  <Button
                    size="small"
                    type={parseFilter === "withData" ? "primary" : "default"}
                    onClick={() => { setParseFilter("withData"); setParsePage(1); }}
                  >
                    {t("monitor.parse.active")}
                  </Button>
                  <Button
                    size="small"
                    type={parseFilter === "noData" ? "primary" : "default"}
                    onClick={() => { setParseFilter("noData"); setParsePage(1); }}
                  >
                    {t("monitor.parse.silent")}
                  </Button>
                </div>
                <div className="lane-actions">
                  <Button size="small" onClick={() => setExpandedPackages(snapshot.parses.map((parseItem) => parseItem.id))}>
                    {t("common.expandAll")}
                  </Button>
                  <Button size="small" onClick={() => setExpandedPackages([])}>
                    {t("common.collapseAll")}
                  </Button>
                  <div ref={parseSearchRef} className="parse-search">
                    <div className="parse-search-controls">
                      <Input
                        size="small"
                        className="parse-search-input"
                        value={parseQuery}
                        onChange={(event) => {
                          setParsePage(1);
                          setParseQuery(event.target.value);
                          setParseSearchOpen(true);
                          if (!event.target.value) setParseSearchTargetPkgIds(null);
                        }}
                        onFocus={() => setParseSearchOpen(true)}
                        onKeyDown={(event) => void onParseSearchKeyDown(event)}
                        placeholder={t("monitor.parse.searchPlaceholder")}
                        allowClear
                      />
                    </div>
                    <div
                      className={`parse-search-results ${parseSearchOpen && parseQuery.trim() ? "" : "hidden"}`}
                    >
                      {parseSearchGroups.length === 0 && (
                        <div className="parse-search-item">{t("monitor.parse.noSearchResults")}</div>
                      )}
                      {parseSearchGroups.map((group) => (
                        <div key={group.pkg.id} className="parse-search-group">
                          <div
                            className={`parse-search-item parse-search-group-title ${parseSearchFlatItems[parseSearchActiveIndex]?.key === `pkg:${group.pkg.id}` ? "active" : ""}`}
                            onClick={() =>
                              void onSelectParsePackage(
                                group.pkg.id,
                                group.pkg.package_name,
                              )
                            }
                          >
                            {group.pkg.package_name} {t("monitor.parse.packageLabel")}{" "}
                            {group.logsMatched.length
                              ? `(${group.logsMatched.length})`
                              : ""}
                          </div>
                          {group.logsMatched.map((logItem) => (
                            <div
                              key={logItem.id}
                              className={`parse-search-item child ${parseSearchFlatItems[parseSearchActiveIndex]?.key === `log:${logItem.id}` ? "active" : ""}`}
                              onClick={() =>
                                void onSelectParseLog(
                                  group.pkg.id,
                                  logItem.id,
                                  group.pkg.package_name,
                                  logItem.name,
                                )
                              }
                            >
                              {group.pkg.package_name} {t("monitor.parse.logTypeLabel")} {logItem.name}
                            </div>
                          ))}
                        </div>
                      ))}
                    </div>
                  </div>
                </div>
              </div>
              <div className="lane-scroll">
                {parsePageItems.map((parseItem, index) => {
                  const isExpanded = expandedPackages.includes(parseItem.id);
                  const showLogs = parseQuery.trim()
                    ? parseItem.logs
                    : parseFilter === "withData"
                      ? parseItem.logs.filter((l) => l.metrics.log_rate_eps > 0)
                      : parseFilter === "noData"
                        ? parseItem.logs.filter((l) => l.metrics.log_rate_eps === 0)
                        : parseItem.logs;
                  const packageTone = PACKAGE_ICON_TONES[index % PACKAGE_ICON_TONES.length];
                  return (
                    <section
                      key={parseItem.id}
                      className={nodeClass("node node--package", parseItem.id, "package")}
                      onMouseEnter={(e) => {
                        setHoveredNode(parseItem.id);
                        const related = e.relatedTarget;
                        if (!(related instanceof Node) || !e.currentTarget.contains(related)) {
                          setSweepNode(parseItem.id);
                        }
                      }}
                      onMouseLeave={() => { setHoveredNode(""); setSweepNode(""); }}
                    >
                      <div className="node__header">
                        <div
                          className="node__parse-row"
                          onClick={(e) => {
                            e.stopPropagation();
                            void openParseTimeseries(
                              "parse",
                              parseItem.id,
                              parseItem.package_name,
                              parseItem.package_name,
                            );
                          }}
                        >
                          <div className="node__title node__title--with-icon">
                            <span className={`node__package-icon-chip node__package-icon-chip--${packageTone}`} aria-hidden="true">
                              <Database className="node__package-icon" size={16} strokeWidth={2.1} />
                            </span>
                            <span>{parseItem.package_name}</span>
                          </div>
                          <Typography.Text className="node__summary" type="secondary">
                            {t("monitor.parse.packageSummary", {
                              rate: fmtRate(parseItem.metrics.log_rate_eps),
                              count: fmtCount(parseItem.metrics.log_count),
                              logs: showLogs.length,
                            })}
                          </Typography.Text>
                        </div>
                        <Button
                          className="node__collapse-btn"
                          size="small"
                          type="text"
                          style={{ opacity: 0.45 }}
                          icon={<ChevronDown size={14} style={{ transform: isExpanded ? 'rotate(180deg)' : 'none', transition: 'transform .2s' }} />}
                          onClick={(event) => {
                            event.stopPropagation();
                            togglePackage(parseItem.id);
                          }}
                        />
                      </div>
                      {isExpanded && (
                        <div className="node__children">
                          {showLogs.map((logItem) => (
                            <article
                              key={logItem.id}
                              className={nodeClass(
                                "node__leaf node__leaf--log",
                                logItem.id,
                                "log",
                              )}
                              onMouseEnter={() => setHoveredNode(logItem.id)}
                              onMouseLeave={() => setHoveredNode("")}
                              onClick={(event) => {
                                event.stopPropagation();
                                void openDetail(logItem.id);
                              }}
                            >
                              <div className="node__leaf-head">
                                <div className="node__title node__title--with-icon node__title--leaf">
                                  <FileText className="node__leaf-title-icon" size={14} strokeWidth={2} aria-hidden="true" />
                                  <span>{logItem.name}</span>
                                </div>
                                <div className="metric-inline-badges">
                                  <span className="metric-inline-badge">
                                    {t("monitor.metric.rate")} {fmtRate(logItem.metrics.log_rate_eps)}
                                  </span>
                                  <span className="metric-inline-badge">
                                    {t("monitor.metric.count")} {fmtCount(logItem.metrics.log_count)}
                                  </span>
                                </div>
                              </div>
                            </article>
                          ))}
                        </div>
                      )}
                    </section>
                  );
                })}
                {parseTotalPages > 1 && (
                  <div style={{ display: "flex", justifyContent: "center", gap: 8, padding: "8px 0" }}>
                    <Button size="small" disabled={parsePage <= 1} onClick={() => setParsePage((p) => p - 1)}>◀</Button>
                    <span style={{ fontSize: 12, fontFamily: "var(--font-mono)", color: "var(--text-sub)", padding: "2px 0" }}>
                      {t("monitor.parse.pageInfo", { page: parsePage, total: parseTotalPages })}
                    </span>
                    <Button size="small" disabled={parsePage >= parseTotalPages} onClick={() => setParsePage((p) => p + 1)}>▶</Button>
                  </div>
                )}
              </div>
            </section>

            <section className="lane">
              <div className="lane-head">
                <div className="filter-toggle" style={{ display: "flex", alignItems: "center", gap: 8 }}>
                <div
                  className={`lane-title lane-title-clickable lane-title--with-icon ${selectedNode === "__sink__" ? "selected" : ""}`}
                  onClick={() =>
                    void openParseTimeseries(
                      "sink",
                      "__sink__",
                      "__sink__",
                    )
                  }
                >
                  <span className="lane-title__label">
                    <SendHorizontal className="lane-title__icon" size={14} strokeWidth={2.1} aria-hidden="true" />
                    <span>{t("monitor.layer.sink")}</span>
                  </span>
                </div>
                <Button size="small" type={sinkFilter === "withData" ? "primary" : "default"} onClick={() => setSinkFilter("withData")}>{t("monitor.parse.active")}</Button>
                <Button size="small" type={sinkFilter === "noData" ? "primary" : "default"} onClick={() => setSinkFilter("noData")}>{t("monitor.parse.silent")}</Button>
                </div>
                <div className="lane-actions">
                  <Button size="small" onClick={() => setExpandedGroups(filteredSinks.map((group) => group.id))}>
                    {t("common.expandAll")}
                  </Button>
                  <Button size="small" onClick={() => setExpandedGroups([])}>
                    {t("common.collapseAll")}
                  </Button>
                </div>
              </div>
              <div className="lane-scroll">
                <article
                  className={nodeClass(
                    `node node--miss ${missHasData ? "node--miss-alert" : "node--miss-muted"}`,
                    snapshot.miss.id,
                    "miss",
                  )}
                  onMouseEnter={() => setHoveredNode(snapshot.miss.id)}
                  onMouseLeave={() => setHoveredNode("")}
                  onClick={() => void openDetail(snapshot.miss.id)}
                >
                  <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: 8 }}>
                    <div className="node__title node__title--with-icon" style={{ marginBottom: 0 }}>
                      <Ban className="node__miss-title-icon" size={15} strokeWidth={2} aria-hidden="true" />
                      <span>{snapshot.miss.name}</span>
                    </div>
                    <div className="metric-badges" style={{ marginTop: 0 }}>
                      <span className="metric-badge">
                        {t("monitor.metric.total")} {fmtCount(snapshot.miss.metrics.log_count)}
                      </span>
                    </div>
                  </div>
                  <div className="node__sub">{t("monitor.miss.description")}</div>
                </article>
                {filteredSinks.map((group) => {
                  const isExpanded = expandedGroups.includes(group.id);
                  const handleGroupClick = () => {
                    void openParseTimeseries(
                      "sink",
                      group.id,
                      group.sink_group,
                      undefined,
                      group.sink_group,
                    );
                  };
                  return (
                    <section
                      key={group.id}
                      className={nodeClass("node node--group", group.id, "group")}
                      onMouseEnter={(e) => {
                        setHoveredNode(group.id);
                        const related = e.relatedTarget;
                        if (!(related instanceof Node) || !e.currentTarget.contains(related)) {
                          setSweepNode(group.id);
                        }
                      }}
                      onMouseLeave={() => { setHoveredNode(""); setSweepNode(""); }}
                      onClick={handleGroupClick}
                    >
                      <div className="node__header">
                        <div className="node__group-row">
                          <span className="node__package-icon-chip node__package-icon-chip--amber" aria-hidden="true">
                            <Inbox className="node__package-icon" size={16} strokeWidth={2.1} />
                          </span>
                          <div>
                            <div className="node__title">
                              {group.sink_group}
                            </div>
                            <Typography.Text className="node__summary" type="secondary">
                              {fmtRate(group.metrics.log_rate_eps)} /{" "}
                              {fmtCount(group.metrics.log_count)} · {t("monitor.sink.outputTargets", { count: group.sinks.length })}
                            </Typography.Text>
                          </div>
                        </div>
                        <Button
                          className="node__collapse-btn"
                          size="small"
                          type="text"
                          style={{ opacity: 0.45 }}
                          icon={<ChevronDown size={14} style={{ transform: isExpanded ? 'rotate(180deg)' : 'none', transition: 'transform .2s' }} />}
                          onClick={(event) => {
                            event.stopPropagation();
                            toggleGroup(group.id);
                          }}
                        />
                      </div>
                      {isExpanded && (
                        <div className="node__children">
                          {group.sinks.map((sinkItem) => (
                            <article
                              key={sinkItem.id}
                              className={nodeClass(
                                "node__leaf node__leaf--sink",
                                sinkItem.id,
                                "sink",
                              )}
                              onMouseEnter={() => setHoveredNode(sinkItem.id)}
                              onMouseLeave={() => setHoveredNode("")}
                              onClick={(event) => {
                                event.stopPropagation();
                                void openDetail(sinkItem.id);
                              }}
                            >
                              <div className="node__leaf-head">
                                <div className="node__title">{sinkItem.sink_name}</div>
                                <div className="metric-inline-badges">
                                  <span className="metric-inline-badge">
                                    {t("monitor.metric.rate")} {fmtRate(sinkItem.metrics.log_rate_eps)}
                                  </span>
                                  <span className="metric-inline-badge">
                                    {t("monitor.metric.count")} {fmtCount(sinkItem.metrics.log_count)}
                                  </span>
                                </div>
                              </div>
                            </article>
                          ))}
                        </div>
                      )}
                    </section>
                  );
                })}
              </div>
            </section>
          </div>
        )}
      </div>

      <aside
        ref={detailPanelRef}
        className={`detail-panel card ${selectedNode ? "open" : ""} ${detailFullscreen ? "fullscreen" : ""}`}
        style={{ height: detailFullscreen ? undefined : `${detailPanelHeight}px` }}
        onClick={(event) => event.stopPropagation()}
      >
        <div className="detail-resize-bar">
          <div
            className="detail-drag-handle"
            onPointerDown={onDetailPanelResizeStart}
            title={t("monitor.detail.dragResize")}
          />
        </div>
        <div className="detail-panel-head">
          <div className="detail-panel-head-left">
            <span className="detail-heading-label">
              <ChartLine className="detail-heading-icon" size={16} strokeWidth={2} aria-hidden="true" />
              <Typography.Text style={{ fontSize: 13, fontWeight: 600, fontFamily: "var(--font-mono)", color: "var(--detail-heading-color, var(--accent))" }}>{t("monitor.detail.nodeDetail")}</Typography.Text>
            </span>
            {detailNodePill && (
              <span className={`detail-node-pill detail-node-pill--${detailNodePillType}`}>
                {detailNodePill}
              </span>
            )}
            {detailViewMode === "node" && detail && (
              <>
                <span className="detail-type-badge">{detail.node_type}</span>
                {!isMissSelected && (
                  <span className="detail-head-meta">
                    <span className="detail-head-meta-label">{t("monitor.metric.rate")}</span>
                    <span className="detail-head-meta-value">{fmtRate(detail.metrics.log_rate_eps)}</span>
                  </span>
                )}
                <span className="detail-head-meta">
                  <span className="detail-head-meta-label">
                    {isMissSelected ? t("monitor.metric.total") : t("monitor.metric.count")}
                  </span>
                  <span className="detail-head-meta-value">{fmtCount(detail.metrics.log_count)}</span>
                </span>
                {!isMissSelected && series && (
                  <>
                    <Divider orientation="vertical" style={{ margin: "0 2px", borderColor: "rgba(228,77,38,0.18)" }} />
                    <span className="detail-head-meta">
                      <span className="detail-head-meta-label">{t("monitor.metric.sampleInterval")}</span>
                      <span className="detail-head-meta-value">{series.step_secs}s</span>
                    </span>
                    <span className="detail-head-meta">
                      <span className="detail-head-meta-label">{t("monitor.metric.statWindow")}</span>
                      <span className="detail-head-meta-value">
                        {(detailTrendMetricMode === "count" ? series.step_secs : series.rate_window_secs)}s
                      </span>
                    </span>
                  </>
                )}
              </>
            )}
            {detailViewMode === "node" && !detail && series && (
              <>
                <Divider orientation="vertical" style={{ margin: "0 2px", borderColor: "rgba(228,77,38,0.18)" }} />
                <span className="detail-head-meta">
                  <span className="detail-head-meta-label">{t("monitor.metric.sampleInterval")}</span>
                  <span className="detail-head-meta-value">{series.step_secs}s</span>
                </span>
                <span className="detail-head-meta">
                  <span className="detail-head-meta-label">{t("monitor.metric.statWindow")}</span>
                  <span className="detail-head-meta-value">{detailTrendMetricMode === "count" ? series.step_secs : series.rate_window_secs}s</span>
                </span>
              </>
            )}
            {detailViewMode === "scope" && parseSeriesList && parseSeriesList.length > 0 && (
              <>
                <Divider orientation="vertical" style={{ margin: "0 2px", borderColor: "rgba(228,77,38,0.18)" }} />
                <span className="detail-head-meta">
                  <span className="detail-head-meta-label">{t("monitor.metric.sampleInterval")}</span>
                  <span className="detail-head-meta-value">{parseSeriesList[0].step_secs ?? 0}s</span>
                </span>
                <span className="detail-head-meta">
                  <span className="detail-head-meta-label">{t("monitor.metric.statWindow")}</span>
                  <span className="detail-head-meta-value">
                    {(detailTrendMetricMode === "count"
                      ? parseSeriesList[0].step_secs
                      : parseSeriesList[0].rate_window_secs) ?? 0}s
                  </span>
                </span>
              </>
            )}
            {drawerLoading && (
              <Typography.Text type="secondary" style={{ fontSize: 11 }}>{t("common.loading")}</Typography.Text>
            )}
          </div>
          <div className="detail-panel-head-right">
            {(detail || parseSeriesList) && (
              <Space>
                {((detailViewMode === "node" && !isMissSelected) ||
                  detailViewMode === "scope") && (
                  <div style={{ display: "inline-flex", gap: 6 }}>
                    <Button
                      size="small"
                      type={detailTrendMetricMode === "rate" ? "primary" : "default"}
                      onClick={() => void switchDetailTrendMetricMode("rate")}
                    >
                      {t("monitor.metric.rate")}
                    </Button>
                    <Button
                      size="small"
                      type={detailTrendMetricMode === "count" ? "primary" : "default"}
                      onClick={() => void switchDetailTrendMetricMode("count")}
                    >
                      {t("monitor.metric.count")}
                    </Button>
                  </div>
                )}
                <Typography.Text type="secondary" style={{ fontSize: 12 }}>{t("monitor.detail.realtimeRefresh")}</Typography.Text>
                <Switch
                  size="small"
                  checked={autoRefreshEnabled && detailTrendAutoRefresh}
                  onChange={setDetailTrendAutoRefresh}
                  disabled={!autoRefreshEnabled || isTimeSelectionPending}
                />
              </Space>
            )}
            <button
              className="detail-fullscreen-btn"
              title={detailFullscreen ? t("monitor.detail.exitFullscreen") : t("monitor.detail.fullscreen")}
              onClick={() => setDetailFullscreen((v) => !v)}
            >
              {detailFullscreen ? <Minimize2 size={13} /> : <Maximize2 size={13} />}
            </button>
            <button
              className="drawer-close"
              onClick={() => {
                beginDetailRequest();
                setDrawerLoading(false);
                setDetailFullscreen(false);
                setSelectedNode("");
                setParseSeriesList(null);
                setDetailNodePill("");
                setHiddenScopeSeriesNames([]);
                setScopeSeriesRequest(null);
                setDetailViewMode("node");
              }}
            >
              ✕
            </button>
          </div>
        </div>

        <div className="detail-panel-body">
          {drawerError && (
            <p className="error">{t("common.errorWithMessage", { message: drawerError })}</p>
          )}
          {!drawerError &&
            detailViewMode === "scope" &&
            parseSeriesList && (
              <ScopeTrendPanel
                loading={drawerLoading}
                parseMultiSeries={parseMultiSeries}
                visibleParseMultiSeries={visibleParseMultiSeries}
                hiddenScopeSeriesNames={hiddenScopeSeriesNames}
                accentColor={accentColor}
                onToggleSeries={(name) =>
                  setHiddenScopeSeriesNames((prev) =>
                    prev.includes(name)
                      ? prev.filter((item) => item !== name)
                      : [...prev, name],
                  )
                }
                formatRate2={formatRate2}
                formatCount2={formatCount2}
                metricMode={detailTrendMetricMode}
                xMin={scopeChartRange.xMin}
                xMax={scopeChartRange.xMax}
              />
            )}
          {!drawerError &&
            detailViewMode === "node" &&
            detail && (
              <>
                {!isMissSelected && (
                  <section className="detail-col">
                    <Spin spinning={drawerLoading}>
                      <TimeSeriesChart
                        key={`node-${detailTrendMetricMode}`}
                        title={
                          detailTrendMetricMode === "count"
                            ? t("monitor.detail.countTrend")
                            : t("monitor.detail.rateTrend")
                        }
                        points={[]}
                        multiSeries={
                          detailChartPoints.length > 0
                            ? [{ name: detailNodePill || selectedNode, points: detailChartPoints }]
                            : undefined
                        }
                        color={accentColor}
                        legendPosition="bottom"
                        legendAlign="center"
                        legendFontSize="10px"
                        legendMarkerSize={5}
                        valueFormatter={
                          detailTrendMetricMode === "count" ? formatCount2 : formatRate2
                        }
                        axisValueFormatter={
                          detailTrendMetricMode === "count" ? formatCount2 : formatRate2
                        }
                        minY={0}
                        yTickAmount={6}
                        xMin={detailChartRange.xMin}
                        xMax={detailChartRange.xMax}
                      />
                    </Spin>
                  </section>
                )}

                {isMissSelected && (
                  <section className={`detail-col detail-miss-col ${detailFullscreen ? "detail-miss-col--fullscreen" : ""}`}>
                    <div className="miss-shell">
                      <div className="miss-panel-head">
                        <div className="miss-panel-meta">
                          <div className="panel-title">{t("monitor.miss.rawLogs")}</div>
                          <div className="miss-page-meta">
                            {missTotal > missLogs.length
                              ? t("monitor.miss.latestHint", { total: missTotal })
                              : `${t("monitor.metric.total")} ${fmtCount(missLogs.length)}`}
                          </div>
                        </div>
                        <div className="miss-query-toolbar">
                          {snapshot && snapshot.miss.available_sources.includes("file") && snapshot.miss.available_sources.includes("vlog") && (
                            <Segmented
                              size="small"
                              value={missSource}
                              onChange={(val) => void handleMissSourceChange(val as "vlog" | "file")}
                              options={[
                                { label: "File", value: "file" },
                                { label: "Vlog", value: "vlog" },
                              ]}
                            />
                          )}
                          <Button
                            size="small"
                            onClick={() => void loadMissedLogs(false)}
                            disabled={missLogsLoading}
                          >
                            {t("monitor.miss.refreshCurrentPage")}
                          </Button>
                          <Button size="small" onClick={() => void onExportMissed()} disabled={missExporting}>
                            {missExporting ? t("monitor.miss.exporting") : t("monitor.miss.exportData")}
                          </Button>
                          <Button size="small" danger onClick={onClearMissed} disabled={missClearing}>
                            {missClearing ? t("monitor.miss.clearing") : t("monitor.miss.clearData")}
                          </Button>
                        </div>
                      </div>
                      {missLogsLoading && <p>{t("monitor.miss.loading")}</p>}
                      {!missLogsLoading && missLogsError && (
                        <p className="error">{t("common.errorWithMessage", { message: missLogsError })}</p>
                      )}
                      {!missLogsLoading &&
                        !missLogsError &&
                        missLogs.length === 0 && <p>{t("monitor.miss.empty")}</p>}
                      {!missLogsLoading &&
                        !missLogsError &&
                        missLogs.length > 0 && (
                          <>
                            <div className="miss-log-viewer">
                              <div ref={missScrollRef} className="miss-scroll">
                                <div className="miss-list">
                                  {missPageItems.map((item, index) => {
                                    const offset = (missPage - 1) * missPageSize;
                                    const rowNo = offset + index + 1;
                                    return (
                                      <article
                                        key={rowNo}
                                        className="miss-record"
                                      >
                                        <span className="miss-record-lineno">{rowNo}</span>
                                        <pre className="miss-record-raw">
                                          {escapeSpecialChars(item.content)}
                                        </pre>
                                      </article>
                                    );
                                  })}
                                </div>
                              </div>
                            </div>
                            <div className="miss-pager">
                              <Pagination
                                size="small"
                                current={missPage}
                                total={missLogs.length}
                                pageSize={missPageSize}
                                showSizeChanger={false}
                                showQuickJumper
                                onChange={onMissPageChange}
                              />
                            </div>
                          </>
                        )}
                    </div>
                  </section>
                )}
              </>
            )}

          {!drawerLoading &&
            !drawerError &&
            !detail &&
            detailViewMode === "node" &&
            (!parseSeriesList || parseSeriesList.length === 0) && (
              <p>{t("monitor.detail.clickNodeForDetail")}</p>
            )}
          {!drawerLoading &&
            !drawerError &&
            detailViewMode === "scope" &&
            parseSeriesList === null && <p>{t("monitor.detail.selectScopeForTimeseries")}</p>}
        </div>
      </aside>
      </>
      )}
    </div>
  );
}
