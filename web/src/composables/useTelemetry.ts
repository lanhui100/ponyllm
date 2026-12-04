import { ref } from 'vue';
import type {
  MetricsSummary,
  TimeseriesHistoryResponse,
  ConnectivityBarSeries,
  RecordedFrame,
} from '../types/telemetry';

export interface TelemetryPoint {
  timestamp: number;
  requests: number;
  ttftMs: number | null;
  tps: number | null;
}

export function useTelemetry() {
  const metrics = ref<MetricsSummary | null>(null);
  const history = ref<TimeseriesHistoryResponse | null>(null);
  const connectivity = ref<ConnectivityBarSeries | null>(null);
  const frames = ref<RecordedFrame[]>([]);
  const loading = ref(false);
  const historyLoading = ref(false);
  const error = ref<string | null>(null);

  async function fetchMetrics() {
    const res = await fetch('/api/metrics', { credentials: 'include' });
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    metrics.value = await res.json();
  }

  async function fetchTimeseries(range: '24h' | '7d' | '30d' | 'all' = '24h') {
    historyLoading.value = true;
    try {
      const res = await fetch(`/api/timeseries?range=${encodeURIComponent(range)}`, {
        credentials: 'include',
      });
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      history.value = await res.json();
    } finally {
      historyLoading.value = false;
    }
  }

  async function fetchConnectivity() {
    const res = await fetch('/api/connectivity', { credentials: 'include' });
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    connectivity.value = await res.json();
  }

  async function fetchFrames(full = true) {
    const res = await fetch(`/api/recorder?full=${full ? 'true' : 'false'}`, {
      credentials: 'include',
    });
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    frames.value = await res.json();
  }

  async function fetchFrameDetail(requestId: string): Promise<RecordedFrame | null> {
    const res = await fetch(`/api/recorder/${encodeURIComponent(requestId)}`, {
      credentials: 'include',
    });
    if (!res.ok) return null;
    return res.json();
  }

  async function loadDashboard(range: '24h' | '7d' | '30d' | 'all' = '24h') {
    loading.value = true;
    error.value = null;
    try {
      await Promise.all([fetchMetrics(), fetchTimeseries(range), fetchConnectivity()]);
    } catch (e) {
      error.value = e instanceof Error ? e.message : '加载遥测数据失败';
    } finally {
      loading.value = false;
    }
  }

  return {
    metrics,
    history,
    connectivity,
    frames,
    loading,
    historyLoading,
    error,
    fetchMetrics,
    fetchTimeseries,
    fetchConnectivity,
    fetchFrames,
    fetchFrameDetail,
    loadDashboard,
  };
}
