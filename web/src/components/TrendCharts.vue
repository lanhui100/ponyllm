<script setup lang="ts">
import { ref, computed, onMounted, onUnmounted, watch, nextTick } from 'vue';
import * as echarts from 'echarts/core';
import { LineChart, BarChart } from 'echarts/charts';
import { GridComponent, TooltipComponent, LegendComponent } from 'echarts/components';
import { CanvasRenderer } from 'echarts/renderers';
import Icons from './ui/Icons.vue';
import UiTooltip from './ui/UiTooltip.vue';
import UiSegmentedControl from './ui/UiSegmentedControl.vue';
import { useTheme } from '../composables/useTheme';
import type { TelemetryPoint } from '../composables/useTelemetry';
import type { TimeseriesHistoryResponse } from '../types/telemetry';
import { formatChartTimestamp } from '../utils/format';

echarts.use([LineChart, BarChart, GridComponent, TooltipComponent, LegendComponent, CanvasRenderer]);

const props = withDefaults(
  defineProps<{
    history?: TelemetryPoint[];
    historyData?: TimeseriesHistoryResponse | null;
    range?: '24h' | '7d' | '30d' | 'all';
  }>(),
  {
    history: () => [],
    historyData: null,
    range: '24h',
  }
);

const emit = defineEmits<{
  (e: 'update:range', range: '24h' | '7d' | '30d' | 'all'): void;
}>();

const rangeOptions: Array<{ key: '24h' | '7d' | '30d'; label: string }> = [
  { key: '24h', label: '24小时' },
  { key: '7d', label: '7天' },
  { key: '30d', label: '30天' },
];

const effectiveRange = computed(() => (props.range === 'all' ? '30d' : props.range));

const tokenDimension = ref<'type' | 'provider' | 'model'>('type');

// 动态图例项信息结构（支持 Top 2 常驻 + 超出弹窗全部展示）
interface DimensionLegendItem {
  key: string;
  color: string;
  total: number;
}

const activeLegendItems = ref<DimensionLegendItem[]>([]);
const qpsChartRef = ref<HTMLDivElement | null>(null);
const tokenChartRef = ref<HTMLDivElement | null>(null);
const latencyChartRef = ref<HTMLDivElement | null>(null);
const errorChartRef = ref<HTMLDivElement | null>(null);

let qpsChart: echarts.ECharts | null = null;
let tokenChart: echarts.ECharts | null = null;
let latencyChart: echarts.ECharts | null = null;
let errorChart: echarts.ECharts | null = null;

const formatTimestamp = formatChartTimestamp;

const { theme } = useTheme();

const dimensionOptions = [
  { value: 'type', label: '类型' },
  { value: 'provider', label: '提供商' },
  { value: 'model', label: '模型' },
];

function readCssVar(name: string, fallback: string): string {
  if (typeof window === 'undefined' || typeof document === 'undefined') return fallback;
  const val = getComputedStyle(document.documentElement).getPropertyValue(name).trim();
  return val || fallback;
}

function getChartTheme() {
  const isDark = theme.value === 'dark';
  return {
    axisLine: readCssVar('--border-subtle', isDark ? 'rgba(255,255,255,0.09)' : 'rgba(22,21,20,0.09)'),
    splitLine: readCssVar('--border-row', isDark ? 'rgba(255,255,255,0.07)' : 'rgba(22,21,20,0.06)'),
    axisLabel: readCssVar('--text-muted', isDark ? '#848078' : '#68645d'),
    tooltipBg: readCssVar('--surface-l3', isDark ? 'rgba(36,36,42,0.96)' : 'rgba(255,255,255,0.96)'),
    tooltipBorder: readCssVar('--surface-l3-border', isDark ? 'rgba(255,255,255,0.14)' : 'rgba(22,21,20,0.10)'),
    tooltipText: readCssVar('--text-primary', isDark ? '#f3f2ef' : '#161514'),
    accentPrimary: readCssVar('--accent-primary', isDark ? '#e25822' : '#b94418'),
    accentPrimarySoft: isDark ? 'rgba(226, 88, 34, 0.24)' : 'rgba(185, 68, 24, 0.20)',
    accentPrimaryFade: isDark ? 'rgba(226, 88, 34, 0.01)' : 'rgba(185, 68, 24, 0.01)',
    accentSecondary: readCssVar('--accent-secondary', isDark ? '#659c80' : '#3d755b'),
    accentSecondarySoft: isDark ? 'rgba(101, 156, 128, 0.24)' : 'rgba(61, 117, 91, 0.20)',
    accentSecondaryFade: isDark ? 'rgba(101, 156, 128, 0.01)' : 'rgba(61, 117, 91, 0.01)',
    warningDot: readCssVar('--status-warning-dot', isDark ? '#d98c45' : '#c26a1b'),
    dangerDot: readCssVar('--status-danger-dot', isDark ? '#e06c66' : '#b9322c'),
    dangerSoft: isDark ? 'rgba(224, 108, 102, 0.22)' : 'rgba(185, 50, 44, 0.18)',
    dangerFade: isDark ? 'rgba(224, 108, 102, 0.01)' : 'rgba(185, 50, 44, 0.01)',
    neutralBar: isDark ? '#848078' : '#68645d',
    neutralMuted: isDark ? '#5a5752' : '#aba69e',
    reducedMotion: typeof window !== 'undefined' && typeof window.matchMedia === 'function'
      ? window.matchMedia('(prefers-reduced-motion: reduce)').matches
      : false,
  };
}

function getXAxisLabelConfig(labelColor: string) {
  const r = props.range;
  return {
    color: labelColor,
    fontSize: 12,
    hideOverlap: true,
    interval: r === '30d' ? 4 : r === '7d' ? 3 : (index: number) => index % 2 === 0,
  };
}

function getCommonTooltip(ct: ReturnType<typeof getChartTheme>) {
  return {
    trigger: 'axis' as const,
    backgroundColor: ct.tooltipBg,
    borderColor: ct.tooltipBorder,
    borderWidth: 1,
    padding: [8, 12],
    textStyle: {
      color: ct.tooltipText,
      fontSize: 12,
    },
  };
}

const commonGrid = { top: 24, right: 16, bottom: 24, left: 44 };

function formatAxisNumber(val: number): string {
  if (val >= 1_000_000) return `${Math.round(val / 1_000_000)}M`;
  if (val >= 1_000) return `${Math.round(val / 1_000)}K`;
  return Math.round(val).toString();
}

function updateCharts() {
  const ct = getChartTheme();
  const commonTooltip = getCommonTooltip(ct);
  const anim = !ct.reducedMotion;
  const points = props.historyData?.points || [];
  const useHistorical = points.length > 0;

  // Timestamps
  const timestamps = useHistorical
    ? points.map((p) => formatTimestamp(p.timestamp_ms, props.range))
    : props.history.map((h) => formatTimestamp(h.timestamp, '24h'));

  // 1. QPS 折线面积图 (Smooth Line + Area)
  const qpsData = useHistorical ? points.map((p) => p.qps) : props.history.map((h) => h.qps);
  qpsChart?.setOption({
    animation: anim,
    tooltip: commonTooltip,
    grid: commonGrid,
    xAxis: {
      type: 'category',
      data: timestamps,
      boundaryGap: false,
      axisLine: { lineStyle: { color: ct.axisLine } },
      axisTick: { show: false },
      axisLabel: getXAxisLabelConfig(ct.axisLabel),
    },
    yAxis: {
      type: 'value',
      min: 0,
      splitNumber: 4,
      splitLine: { lineStyle: { color: ct.splitLine } },
      axisLabel: {
        color: ct.axisLabel,
        fontSize: 12,
        formatter: (val: number, idx: number) => (idx % 2 === 0 ? formatAxisNumber(val) : ''),
      },
    },
    series: [
      {
        name: 'QPS',
        type: 'line',
        smooth: 0.35,
        showSymbol: false,
        data: qpsData,
        areaStyle: {
          color: new echarts.graphic.LinearGradient(0, 0, 0, 1, [
            { offset: 0, color: ct.accentPrimarySoft },
            { offset: 1, color: ct.accentPrimaryFade },
          ]),
        },
        itemStyle: { color: ct.accentPrimary },
        lineStyle: { width: 2.5 },
      },
    ],
  });

  // 2. Token 吞吐量 柱状分布图 (支持「类型 / 提供商 / 模型」三维切换)
  if (useHistorical) {
    if (tokenDimension.value === 'type') {
      const totalPrompt = points.reduce((acc, p) => acc + (p.prompt_tokens ?? 0), 0);
      const totalCached = points.reduce((acc, p) => acc + (p.cached_tokens ?? 0), 0);
      const totalFresh = Math.max(0, totalPrompt - totalCached);
      const totalComp = points.reduce((acc, p) => acc + (p.completion_tokens ?? 0), 0);

      activeLegendItems.value = [
        { key: '未命中输入', color: ct.axisLabel, total: totalFresh },
        { key: '缓存命中', color: ct.accentSecondary, total: totalCached },
        { key: '输出 Token', color: ct.accentPrimary, total: totalComp },
      ];

      const barSeries = [
        {
          name: '未命中输入',
          type: 'bar' as const,
          stack: 'total',
          barMaxWidth: 18,
          itemStyle: { color: ct.axisLabel, borderRadius: [0, 0, 0, 0] },
          data: points.map((p) => Math.max(0, (p.prompt_tokens ?? 0) - (p.cached_tokens ?? 0))),
        },
        {
          name: '缓存命中',
          type: 'bar' as const,
          stack: 'total',
          barMaxWidth: 18,
          itemStyle: { color: ct.accentSecondary, borderRadius: [0, 0, 0, 0] },
          data: points.map((p) => p.cached_tokens ?? 0),
        },
        {
          name: '输出 Token',
          type: 'bar' as const,
          stack: 'total',
          barMaxWidth: 18,
          itemStyle: { color: ct.accentPrimary, borderRadius: [2, 2, 0, 0] },
          data: points.map((p) => p.completion_tokens ?? 0),
        },
      ];

      tokenChart?.setOption({
        tooltip: {
          ...commonTooltip,
          formatter: (params: any) => {
            if (!Array.isArray(params) || params.length === 0) return '';
            const idx = params[0].dataIndex;
            const pt = points[idx];
            const time = params[0].axisValueLabel || '';
            let html = `<div style="font-weight:600;margin-bottom:4px">${time}</div>`;
            if (pt) {
              html += `<div style="font-size:11px;color:var(--tooltip-muted);margin-bottom:6px">切片请求: ${pt.total_requests.toLocaleString()} 次</div>`;
            }
            let totalTokens = 0;
            for (const item of params) {
              const val = Number(item.value) || 0;
              totalTokens += val;
              const formattedInt = formatAxisNumber(val);
              let pctSuffix = '';
              if (item.seriesName === '缓存命中' && pt) {
                const promptVal = pt.prompt_tokens ?? 0;
                const cachedVal = pt.cached_tokens ?? val;
                if (promptVal > 0) {
                  const pct = Math.min(100, Math.round((cachedVal / promptVal) * 100));
                  pctSuffix = ` [${pct}%]`;
                }
              }
              html += `<div style="display:flex;align-items:center;justify-content:space-between;gap:12px;font-size:12px">
                <span>${item.marker} ${item.seriesName}</span>
                <span style="font-weight:600;font-family:var(--font-mono-family, monospace);font-variant-numeric:tabular-nums">${formattedInt}${pctSuffix} (${val.toLocaleString()} tok)</span>
              </div>`;
            }
            if (params.length > 1) {
              html += `<div style="border-top:1px solid var(--tooltip-divider);margin-top:4px;padding-top:4px;display:flex;justify-content:space-between;font-size:12px;font-weight:600">
                <span>合计</span>
                <span style="font-family:var(--font-mono-family, monospace);font-variant-numeric:tabular-nums">${formatAxisNumber(totalTokens)} (${totalTokens.toLocaleString()} tok)</span>
              </div>`;
            }
            return html;
          },
        },
        legend: {
          show: true,
          top: 0,
          right: 0,
          textStyle: { fontSize: 12, color: ct.axisLabel },
          itemWidth: 10,
          itemHeight: 10,
        },
        grid: { ...commonGrid, top: 32 },
        xAxis: {
          type: 'category',
          data: timestamps,
          axisLine: { lineStyle: { color: ct.axisLine } },
          axisTick: { show: false },
          axisLabel: getXAxisLabelConfig(ct.axisLabel),
        },
        yAxis: {
          type: 'value',
          min: 0,
          splitNumber: 4,
          splitLine: { lineStyle: { color: ct.splitLine } },
          axisLabel: {
            color: ct.axisLabel,
            fontSize: 12,
            formatter: (val: number, idx: number) => (idx % 2 === 0 ? formatAxisNumber(val) : ''),
          },
        },
        series: barSeries,
      }, { notMerge: true });
    } else {
      // Extract aggregate totals across all buckets for ordering
      const totalsByKey = new Map<string, number>();
      points.forEach((p) => {
        const dict = tokenDimension.value === 'provider' ? p.tokens_by_provider : p.tokens_by_model;
        if (dict) {
          Object.entries(dict).forEach(([k, v]) => {
            totalsByKey.set(k, (totalsByKey.get(k) || 0) + (v || 0));
          });
        }
      });

      // Sort keys descending by total tokens
      const sortedKeys = Array.from(totalsByKey.entries())
        .sort((a, b) => b[1] - a[1])
        .map((entry) => entry[0]);

      // Top 5 keys get dedicated bar stacks; if more, 6th becomes '其他'
      const topKeys = sortedKeys.slice(0, 5);
      const remainingKeys = sortedKeys.slice(5);

      const palette = [ct.accentPrimary, ct.accentSecondary, ct.warningDot, ct.neutralBar, ct.dangerDot, ct.neutralMuted];

      const barSeries = topKeys.map((key, idx) => ({
        name: key,
        type: 'bar' as const,
        stack: 'total',
        barMaxWidth: 18,
        itemStyle: { color: palette[idx % palette.length], borderRadius: [2, 2, 0, 0] },
        data: points.map((p) => {
          const dict = tokenDimension.value === 'provider' ? p.tokens_by_provider : p.tokens_by_model;
          return dict?.[key] || 0;
        }),
      }));

      if (remainingKeys.length > 0) {
        barSeries.push({
          name: '其他',
          type: 'bar' as const,
          stack: 'total',
          barMaxWidth: 18,
          itemStyle: { color: ct.neutralMuted, borderRadius: [2, 2, 0, 0] },
          data: points.map((p) => {
            const dict = tokenDimension.value === 'provider' ? p.tokens_by_provider : p.tokens_by_model;
            if (!dict) return 0;
            return remainingKeys.reduce((acc, k) => acc + (dict[k] || 0), 0);
          }),
        });
      }

      // Populate activeLegendItems for custom legend (top 2 + popover for the rest)
      activeLegendItems.value = barSeries.map((s, idx) => ({
        key: s.name,
        color: palette[idx % palette.length],
        total: totalsByKey.get(s.name) ?? (s.name === '其他' ? remainingKeys.reduce((acc, k) => acc + (totalsByKey.get(k) || 0), 0) : 0),
      }));

      // Fallback single total bar if no sub-dimensions yet
      if (barSeries.length === 0) {
        barSeries.push({
          name: 'Token 总量',
          type: 'bar' as const,
          stack: 'total',
          barMaxWidth: 18,
          itemStyle: { color: ct.accentPrimary, borderRadius: [3, 3, 0, 0] },
          data: points.map((p) => p.total_tokens),
        });
        activeLegendItems.value = [];
      }

      tokenChart?.setOption({
        tooltip: {
          ...commonTooltip,
          formatter: (params: any) => {
            if (!Array.isArray(params) || params.length === 0) return '';
            const idx = params[0].dataIndex;
            const pt = points[idx];
            const time = params[0].axisValueLabel || '';
            let html = `<div style="font-weight:600;margin-bottom:4px">${time}</div>`;
            if (pt) {
              html += `<div style="font-size:11px;color:var(--tooltip-muted);margin-bottom:6px">切片请求: ${pt.total_requests.toLocaleString()} 次</div>`;
            }
            let totalTokens = 0;
            for (const item of params) {
              const val = Number(item.value) || 0;
              totalTokens += val;
              const formattedInt = formatAxisNumber(val);
              html += `<div style="display:flex;align-items:center;justify-content:space-between;gap:12px;font-size:12px">
                <span>${item.marker} ${item.seriesName}</span>
                <span style="font-weight:600;font-family:var(--font-mono-family, monospace);font-variant-numeric:tabular-nums">${formattedInt} (${val.toLocaleString()} tok)</span>
              </div>`;
            }
            if (params.length > 1) {
              html += `<div style="border-top:1px solid var(--tooltip-divider);margin-top:4px;padding-top:4px;display:flex;justify-content:space-between;font-size:12px;font-weight:600">
                <span>合计</span>
                <span style="font-family:var(--font-mono-family, monospace);font-variant-numeric:tabular-nums">${formatAxisNumber(totalTokens)} (${totalTokens.toLocaleString()} tok)</span>
              </div>`;
            }
            return html;
          },
        },
        // We use our own custom Vue legend below the switch when in provider/model mode to achieve Top 2 + Hover '+N...'
        legend: {
          show: false,
        },
        grid: { ...commonGrid, top: 12 },
        xAxis: {
          type: 'category',
          data: timestamps,
          axisLine: { lineStyle: { color: ct.axisLine } },
          axisTick: { show: false },
          axisLabel: getXAxisLabelConfig(ct.axisLabel),
        },
        yAxis: {
          type: 'value',
          min: 0,
          splitNumber: 4,
          splitLine: { lineStyle: { color: ct.splitLine } },
          axisLabel: {
            color: ct.axisLabel,
            fontSize: 12,
            formatter: (val: number, idx: number) => (idx % 2 === 0 ? formatAxisNumber(val) : ''),
          },
        },
        series: barSeries,
      }, { notMerge: true });
    }
  } else {
    // Realtime fallback multi-series (Prompt / Completion / Cached)
    const promptData = props.history.map((h) => h.promptThroughput ?? 0);
    const compData = props.history.map((h) => h.completionThroughput ?? (h.tokenThroughput ?? 0));
    const cachedData = props.history.map((h) => h.cachedThroughput ?? 0);
    tokenChart?.setOption({
      tooltip: commonTooltip,
      legend: {
        show: true,
        top: 0,
        right: 0,
        textStyle: { fontSize: 12, color: ct.axisLabel },
        itemWidth: 10,
        itemHeight: 10,
      },
      grid: { ...commonGrid, top: 32 },
      xAxis: {
        type: 'category',
        data: timestamps,
        axisLine: { lineStyle: { color: ct.axisLine } },
        axisTick: { show: false },
        axisLabel: getXAxisLabelConfig(ct.axisLabel),
      },
      yAxis: {
        type: 'value',
        min: 0,
        splitNumber: 4,
        splitLine: { lineStyle: { color: ct.splitLine } },
        axisLabel: {
          color: ct.axisLabel,
          fontSize: 12,
          formatter: (val: number, idx: number) => (idx % 2 === 0 ? formatAxisNumber(val) : ''),
        },
      },
      series: [
        {
          name: '输入 (tok/s)',
          type: 'bar',
          stack: 'realtime',
          barMaxWidth: 16,
          itemStyle: { color: ct.neutralBar },
          data: promptData,
        },
        {
          name: '输出 (tok/s)',
          type: 'bar',
          stack: 'realtime',
          barMaxWidth: 16,
          itemStyle: { color: ct.accentPrimary },
          data: compData,
        },
        {
          name: '缓存 (tok/s)',
          type: 'bar',
          stack: 'realtime',
          barMaxWidth: 16,
          itemStyle: { color: ct.accentSecondary, borderRadius: [2, 2, 0, 0] },
          data: cachedData,
        },
      ],
    }, { notMerge: true });
  }

  // 3. 延迟与速率 波形图 (Waveform / Spline Area)
  const latencyData = useHistorical ? points.map((p) => p.avg_latency_ms) : props.history.map((h) => h.latencyMs);
  latencyChart?.setOption({
    animation: anim,
    tooltip: commonTooltip,
    grid: commonGrid,
    xAxis: {
      type: 'category',
      data: timestamps,
      boundaryGap: false,
      axisLine: { lineStyle: { color: ct.axisLine } },
      axisTick: { show: false },
      axisLabel: getXAxisLabelConfig(ct.axisLabel),
    },
    yAxis: {
      type: 'value',
      min: 0,
      splitNumber: 4,
      splitLine: { lineStyle: { color: ct.splitLine } },
      axisLabel: {
        color: ct.axisLabel,
        fontSize: 12,
        formatter: (val: number, idx: number) => (idx % 2 === 0 ? formatAxisNumber(val) : ''),
      },
    },
    series: [
      {
        name: '平均延迟 (ms)',
        type: 'line',
        smooth: 0.5,
        showSymbol: false,
        data: latencyData,
        areaStyle: {
          color: new echarts.graphic.LinearGradient(0, 0, 0, 1, [
            { offset: 0, color: ct.accentSecondarySoft },
            { offset: 1, color: ct.accentSecondaryFade },
          ]),
        },
        itemStyle: { color: ct.accentSecondary },
        lineStyle: { width: 2.2 },
      },
    ],
  });

  // 4. 故障率 微波阶梯图 (Step Line)
  const errorData = useHistorical ? points.map((p) => p.error_rate) : props.history.map((h) => h.errorRate);
  errorChart?.setOption({
    animation: anim,
    tooltip: commonTooltip,
    grid: commonGrid,
    xAxis: {
      type: 'category',
      data: timestamps,
      boundaryGap: false,
      axisLine: { lineStyle: { color: ct.axisLine } },
      axisTick: { show: false },
      axisLabel: getXAxisLabelConfig(ct.axisLabel),
    },
    yAxis: {
      type: 'value',
      min: 0,
      max: 100,
      splitNumber: 4,
      splitLine: { lineStyle: { color: ct.splitLine } },
      axisLabel: {
        color: ct.axisLabel,
        fontSize: 12,
        formatter: (val: number, idx: number) => (idx % 2 === 0 ? `${Math.round(val)}%` : ''),
      },
    },
    series: [
      {
        name: '故障率 (%)',
        type: 'line',
        step: 'middle',
        showSymbol: false,
        data: errorData,
        areaStyle: {
          color: new echarts.graphic.LinearGradient(0, 0, 0, 1, [
            { offset: 0, color: ct.dangerSoft },
            { offset: 1, color: ct.dangerFade },
          ]),
        },
        itemStyle: { color: ct.dangerDot },
        lineStyle: { width: 2 },
      },
    ],
  });
}

let resizeTimeout: ReturnType<typeof setTimeout> | null = null;
function handleResize() {
  if (resizeTimeout) clearTimeout(resizeTimeout);
  resizeTimeout = setTimeout(() => {
    qpsChart?.resize();
    tokenChart?.resize();
    latencyChart?.resize();
    errorChart?.resize();
  }, 100);
}

function isCanvasSupported(): boolean {
  try {
    if (typeof document === 'undefined') return false;
    const canvas = document.createElement('canvas');
    return !!canvas.getContext?.('2d');
  } catch {
    return false;
  }
}

onMounted(() => {
  if (!isCanvasSupported()) return;
  try {
    if (qpsChartRef.value) qpsChart = echarts.init(qpsChartRef.value);
    if (tokenChartRef.value) tokenChart = echarts.init(tokenChartRef.value);
    if (latencyChartRef.value) latencyChart = echarts.init(latencyChartRef.value);
    if (errorChartRef.value) errorChart = echarts.init(errorChartRef.value);

    updateCharts();
    window.addEventListener('resize', handleResize);
  } catch {
    // Headless test runner without 2d canvas
  }
});

onUnmounted(() => {
  window.removeEventListener('resize', handleResize);
  if (resizeTimeout) {
    clearTimeout(resizeTimeout);
    resizeTimeout = null;
  }
  try {
    qpsChart?.dispose();
    tokenChart?.dispose();
    latencyChart?.dispose();
    errorChart?.dispose();
  } catch {
    // Ignore dispose errors
  }
  qpsChart = null;
  tokenChart = null;
  latencyChart = null;
  errorChart = null;
});

watch(
  [() => props.history, () => props.historyData, () => tokenDimension.value],
  () => {
    updateCharts();
  },
  { deep: true }
);

watch(theme, async () => {
  await nextTick();
  updateCharts();
});
</script>

<template>
  <div class="mb-6">
    <!-- 图表全局头部与周期切换器 -->
    <div class="flex flex-wrap items-center justify-between gap-3 mb-4">
      <div>
        <div class="flex items-center gap-2">
          <h2 class="text-base font-bold text-[var(--text-primary)] tracking-tight">趋势与指标分布</h2>
          <UiTooltip
            content="基于时序聚合引擎，支持 24小时、7天与30天多周期回溯分析，直观掌握并发洪峰、Token用量分布、延迟走势与异常波动。"
            wrap
          >
            <button
              type="button"
              aria-label="指标分布概览说明"
              class="text-[var(--text-muted)] hover:text-[var(--text-primary)] transition-colors cursor-help inline-flex items-center"
            >
              <Icons name="info" size="14" />
            </button>
          </UiTooltip>
          <span
            v-if="range === 'all'"
            class="text-[11px] px-2 py-0.5 rounded-full bg-[var(--surface-inset)] text-[var(--text-muted)] border border-[var(--surface-inset-border)]"
          >
            仅支持近 30 天
          </span>
        </div>
        <p class="text-[13px] text-[var(--text-muted)]">多周期并发、吞吐柱状分布与延迟波形追踪</p>
      </div>

      <!-- 24小时 / 7天 / 30天 Switch 选择器 -->
      <UiSegmentedControl
        :model-value="effectiveRange"
        :options="rangeOptions.map((o) => ({ value: o.key, label: o.label }))"
        aria-label="趋势图表统计周期"
        @update:model-value="emit('update:range', $event as '24h' | '7d' | '30d')"
      />
    </div>

    <!-- 2x2 图表网格 -->
    <div class="grid grid-cols-1 md:grid-cols-2 gap-4">
      <!-- 1. QPS 趋势 -->
      <div class="swiss-card p-5 transition-[border-color,box-shadow] duration-[var(--dur-snappy)] ease-[var(--ease-out-expo)]">
        <div class="flex items-center justify-between mb-2">
          <div class="flex items-center gap-1.5">
            <div class="text-[15px] font-semibold text-[var(--text-primary)]">QPS 并发洪峰</div>
            <UiTooltip
              content="展示选定周期（24小时/7天/30天）内，网关每秒处理的 API 请求频次（Queries Per Second），波峰反映系统流量高峰时刻。"
              wrap
            >
              <button
                type="button"
                aria-label="QPS 说明"
                class="text-[var(--text-muted)] hover:text-[var(--text-primary)] transition-colors cursor-help inline-flex items-center"
              >
                <Icons name="info" size="14" />
              </button>
            </UiTooltip>
          </div>
          <span class="text-[13px] text-[var(--text-muted)] font-mono">req/s</span>
        </div>
        <div ref="qpsChartRef" class="w-full h-44" role="img" aria-label="QPS 并发洪峰趋势图" />
      </div>

      <!-- 2. Token 吞吐量 -->
      <div class="swiss-card p-5 transition-[border-color,box-shadow] duration-[var(--dur-snappy)] ease-[var(--ease-out-expo)]">
        <div class="flex flex-wrap items-center justify-between gap-2 mb-2">
          <div class="flex items-center gap-1.5">
            <div class="text-[15px] font-semibold text-[var(--text-primary)]">Token 吞吐量分布</div>
            <UiTooltip
              content="展示各时间切片内消耗的 Token 总量，支持按「类型（输入/输出/缓存）」、「提供商」或「模型」维度进行堆叠拆解，直观掌握算力与费用分布。"
              wrap
            >
              <button
                type="button"
                aria-label="Token 吞吐说明"
                class="text-[var(--text-muted)] hover:text-[var(--text-primary)] transition-colors cursor-help inline-flex items-center"
              >
                <Icons name="info" size="14" />
              </button>
            </UiTooltip>
          </div>

          <UiSegmentedControl
            :model-value="tokenDimension"
            :options="dimensionOptions"
            size="sm"
            aria-label="Token 统计维度"
            @update:model-value="tokenDimension = $event as 'type' | 'provider' | 'model'"
          />
        </div>

        <!-- Switch 之下行：提供商/模型下的 Top 2 常驻 + 其余 hover 展开图例 -->
        <div
          v-if="tokenDimension !== 'type' && activeLegendItems.length > 0"
          class="flex items-center justify-end gap-2 text-xs mb-1 h-5"
        >
          <div
            v-for="item in activeLegendItems.slice(0, 2)"
            :key="item.key"
            class="flex items-center gap-1 max-w-[140px] truncate text-[var(--text-secondary)] font-mono"
            :title="item.key"
          >
            <span class="inline-block w-2.5 h-2.5 rounded-xs shrink-0" :style="{ backgroundColor: item.color }" />
            <span class="truncate">{{ item.key }}</span>
          </div>

          <UiTooltip v-if="activeLegendItems.length > 2" wrap>
            <span class="inline-flex items-center px-1.5 py-0.5 rounded text-[11px] font-medium bg-[var(--surface-inset)] text-[var(--text-secondary)] border border-[var(--surface-inset-border)] hover:text-[var(--text-primary)] cursor-help transition-colors select-none">
              +{{ activeLegendItems.length - 2 }} ...
            </span>
            <template #content>
              <div class="space-y-1.5 min-w-[160px] py-0.5">
                <div class="text-[11px] font-semibold text-[var(--tooltip-muted)] pb-1 border-b border-[var(--tooltip-divider)]">全部图例 ({{ activeLegendItems.length }})</div>
                <div
                  v-for="it in activeLegendItems"
                  :key="it.key"
                  class="flex items-center justify-between gap-3 text-xs"
                >
                  <div class="flex items-center gap-1.5 min-w-0">
                    <span class="inline-block w-2.5 h-2.5 rounded-xs shrink-0" :style="{ backgroundColor: it.color }" />
                    <span class="truncate text-white/90">{{ it.key }}</span>
                  </div>
                  <span class="font-mono text-white/70 tabular-nums shrink-0">{{ formatAxisNumber(it.total) }}</span>
                </div>
              </div>
            </template>
          </UiTooltip>
        </div>
        <div v-else-if="tokenDimension !== 'type'" class="h-5 mb-1" />

        <div ref="tokenChartRef" class="w-full h-44" role="img" aria-label="Token 吞吐量分布图" />
      </div>

      <!-- 3. 平均响应延迟 -->
      <div class="swiss-card p-5 transition-[border-color,box-shadow] duration-[var(--dur-snappy)] ease-[var(--ease-out-expo)]">
        <div class="flex items-center justify-between mb-2">
          <div class="flex items-center gap-1.5">
            <div class="text-[15px] font-semibold text-[var(--text-primary)]">平均响应延迟</div>
            <UiTooltip
              content="展示网关端到端平均处理延迟（毫秒），平缓低位代表性能优异，尖峰通常代表上游排队或公网波动。"
              wrap
            >
              <button
                type="button"
                aria-label="延迟说明"
                class="text-[var(--text-muted)] hover:text-[var(--text-primary)] transition-colors cursor-help inline-flex items-center"
              >
                <Icons name="info" size="14" />
              </button>
            </UiTooltip>
          </div>
          <span class="text-[13px] text-[var(--text-muted)] font-mono">ms</span>
        </div>
        <div ref="latencyChartRef" class="w-full h-44" role="img" aria-label="平均响应延迟趋势图" />
      </div>

      <!-- 4. 故障率异常波动 -->
      <div class="swiss-card p-5 transition-[border-color,box-shadow] duration-[var(--dur-snappy)] ease-[var(--ease-out-expo)]">
        <div class="flex items-center justify-between mb-2">
          <div class="flex items-center gap-1.5">
            <div class="text-[15px] font-semibold text-[var(--text-primary)]">故障率异常波动</div>
            <UiTooltip
              content="展示各周期切片内失败请求（上游 5xx、超时或鉴权失败）占总请求的比例。系统正常运转时应稳定在 0% 底部基准线。"
              wrap
            >
              <button
                type="button"
                aria-label="故障率说明"
                class="text-[var(--text-muted)] hover:text-[var(--text-primary)] transition-colors cursor-help inline-flex items-center"
              >
                <Icons name="info" size="14" />
              </button>
            </UiTooltip>
          </div>
          <span class="text-[13px] text-[var(--text-muted)] font-mono">%</span>
        </div>
        <div ref="errorChartRef" class="w-full h-44" role="img" aria-label="故障率异常波动趋势图" />
      </div>
    </div>
  </div>
</template>
