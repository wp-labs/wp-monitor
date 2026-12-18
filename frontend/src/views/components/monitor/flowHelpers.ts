import type {
  LayerSnapshot,
  MetricsSnapshot,
  NodeMetricsItem,
} from '@/types/monitor';

// 数据减少时退到最后一个有效页，空列表保留第一页。
export function clampPage(page: number, totalPages: number) {
  return Math.max(1, Math.min(page, totalPages));
}

export function applyMetricsToSnapshot(
  snapshot: LayerSnapshot,
  items: NodeMetricsItem[],
): LayerSnapshot {
  const map = new Map<string, MetricsSnapshot>(
    items.map((item) => [item.node_id, item.metrics]),
  );

  const nextSources = snapshot.sources.map((sourceNode) => ({
    ...sourceNode,
    metrics: map.get(sourceNode.id) ?? sourceNode.metrics,
  }));

  const nextParses = snapshot.parses.map((parseItem) => {
    const nextLogs = parseItem.logs.map((logItem) => ({
      ...logItem,
      metrics: map.get(logItem.id) ?? logItem.metrics,
    }));
    return {
      ...parseItem,
      metrics: map.get(parseItem.id) ?? parseItem.metrics,
      logs: nextLogs,
    };
  });

  const nextSinks = snapshot.sinks.map((group) => {
    const nextLeaves = group.sinks.map((sink) => ({
      ...sink,
      metrics: map.get(sink.id) ?? sink.metrics,
    }));
    return {
      ...group,
      metrics: map.get(group.id) ?? group.metrics,
      sinks: nextLeaves,
    };
  });

  return {
    ...snapshot,
    sources: nextSources,
    parses: nextParses,
    sinks: nextSinks,
    miss: {
      ...snapshot.miss,
      metrics: map.get(snapshot.miss.id) ?? snapshot.miss.metrics,
    },
  };
}

export function fmtRate(value: number) {
  return `${value.toFixed(2)} e/s`;
}

export function fmtCount(value: number) {
  if (value >= 1_000_000) return `${(value / 1_000_000).toFixed(1)}M`;
  if (value >= 1_000) return `${(value / 1_000).toFixed(1)}k`;
  return `${value}`;
}

export function fmtPercentWithMin(value: number, digits = 2) {
  if (!Number.isFinite(value)) return (0).toFixed(digits);
  const min = 10 ** (-digits);
  if (value > 0 && value < min) return min.toFixed(digits);
  return value.toFixed(digits);
}
