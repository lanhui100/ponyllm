<script setup lang="ts">
import { ref, onMounted, onUnmounted, watch, nextTick } from 'vue';
import * as echarts from 'echarts';
import type { TimeseriesHistoryResponse } from '../types/telemetry';
import { formatTokenHuman } from '../utils/format';

const props = defineProps<{
  history: TimeseriesHistoryResponse | null;
}>();

const throughputEl = ref<HTMLElement | null>(null);
const latencyEl = ref<HTMLElement | null>(null);
const requestsEl = ref<HTMLElement | null>(null);
const cacheEl = ref<HTMLElement | null>(null);

let charts: echarts.ECharts[] = [];

function renderCharts() {
  const buckets = props.history?.buckets ?? [];
  const labels = buckets.map((b) => b.label);

  const ensureChart = (el: HTMLElement | null, idx: number): echarts.ECharts | null => {
    if (!el) return null;
    if (!charts[idx]) {
      charts[idx] = echarts.init(el);
    }
    return charts[idx];
  };

  const sansFont = '"Inter Variable", "PingFang SC", "Hiragino Sans GB", "Microsoft YaHei", "Noto Sans SC", sans-serif';
  const monoFont = '"JetBrains Mono Variable", "PingFang SC", "Hiragino Sans GB", "Microsoft YaHei", "Noto Sans SC", monospace';
  const commonGrid = { left: 46, right: 16, top: 24, bottom: 26 };
  const chartTextStyle = { fontFamily: sansFont };
  const axisLabelStyle = { color: '#64748b', fontSize: 11, fontFamily: monoFont };
  const splitLineStyle = { lineStyle: { color: 'rgba(148, 163, 184, 0.2)', type: 'dashed' as const } };

  // 1. Token Throughput (3 dimensions: Prompt / Completion / Cached)
  const c1 = ensureChart(throughputEl.value, 0);
  if (c1) {
    c1.setOption({
      textStyle: chartTextStyle,
      tooltip: { trigger: 'axis', textStyle: { fontFamily: sansFont } },
      legend: { top: 0, right: 0, itemWidth: 10, itemHeight: 10, textStyle: { fontSize: 11, color: '#475569', fontFamily: sansFont } },
      grid: commonGrid,
      xAxis: { type: 'category', data: labels, axisLabel: axisLabelStyle, axisLine: { lineStyle: { color: '#cbd5e1' } } },
      yAxis: {
        type: 'value',
        axisLabel: { ...axisLabelStyle, formatter: (v: number) => formatTokenHuman(v) },
        splitLine: splitLineStyle,
      },
      series: [
        {
          name: '输入',
          type: 'bar',
          stack: 'tokens',
          itemStyle: { color: '#0f766e', borderRadius: [0, 0, 0, 0] },
          data: buckets.map((b) => Math.max(0, b.prompt_tokens - b.cached_tokens)),
        },
        {
          name: '缓存命中',
          type: 'bar',
          stack: 'tokens',
          itemStyle: { color: '#14b8a6' },
          data: buckets.map((b) => b.cached_tokens),
        },
        {
          name: '输出',
          type: 'bar',
          stack: 'tokens',
          itemStyle: { color: '#f97316', borderRadius: [3, 3, 0, 0] },
          data: buckets.map((b) => b.completion_tokens),
        },
      ],
    });
  }

  // 2. Latency (TTFT ms & TPS)
  const c2 = ensureChart(latencyEl.value, 1);
  if (c2) {
    c2.setOption({
      textStyle: chartTextStyle,
      tooltip: { trigger: 'axis', textStyle: { fontFamily: sansFont } },
      legend: { top: 0, right: 0, itemWidth: 10, itemHeight: 10, textStyle: { fontSize: 11, color: '#475569', fontFamily: sansFont } },
      grid: { ...commonGrid, right: 44 },
      xAxis: { type: 'category', data: labels, axisLabel: axisLabelStyle, axisLine: { lineStyle: { color: '#cbd5e1' } } },
      yAxis: [
        { type: 'value', axisLabel: { ...axisLabelStyle, formatter: '{value}ms' }, splitLine: splitLineStyle },
        { type: 'value', axisLabel: { ...axisLabelStyle, formatter: '{value}t/s' }, splitLine: { show: false } },
      ],
      series: [
        {
          name: 'TTFT',
          type: 'line',
          smooth: true,
          symbol: 'none',
          itemStyle: { color: '#f97316' },
          lineStyle: { width: 2, color: '#f97316' },
          areaStyle: { color: 'rgba(249, 115, 22, 0.12)' },
          data: buckets.map((b) => b.avg_ttft_ms ?? 0),
        },
        {
          name: 'TPS',
          type: 'line',
          yAxisIndex: 1,
          smooth: true,
          symbol: 'none',
          itemStyle: { color: '#0d9488' },
          lineStyle: { width: 2, color: '#0d9488' },
          data: buckets.map((b) => b.avg_tps ?? 0),
        },
      ],
    });
  }

  // 3. Request Volume & Failures
  const c3 = ensureChart(requestsEl.value, 2);
  if (c3) {
    c3.setOption({
      textStyle: chartTextStyle,
      tooltip: { trigger: 'axis', textStyle: { fontFamily: sansFont } },
      legend: { top: 0, right: 0, itemWidth: 10, itemHeight: 10, textStyle: { fontSize: 11, color: '#475569', fontFamily: sansFont } },
      grid: commonGrid,
      xAxis: { type: 'category', data: labels, axisLabel: axisLabelStyle, axisLine: { lineStyle: { color: '#cbd5e1' } } },
      yAxis: { type: 'value', axisLabel: axisLabelStyle, splitLine: splitLineStyle },
      series: [
        {
          name: '成功请求',
          type: 'bar',
          stack: 'req',
          itemStyle: { color: '#0f172a', borderRadius: [0, 0, 0, 0] },
          data: buckets.map((b) => Math.max(0, b.requests - b.failed_requests)),
        },
        {
          name: '失败请求',
          type: 'bar',
          stack: 'req',
          itemStyle: { color: '#e11d48', borderRadius: [3, 3, 0, 0] },
          data: buckets.map((b) => b.failed_requests),
        },
      ],
    });
  }

  // 4. Cache Hit Rate %
  const c4 = ensureChart(cacheEl.value, 3);
  if (c4) {
    c4.setOption({
      textStyle: chartTextStyle,
      tooltip: { trigger: 'axis', textStyle: { fontFamily: sansFont }, valueFormatter: (v: unknown) => `${v}%` },
      grid: commonGrid,
      xAxis: { type: 'category', data: labels, axisLabel: axisLabelStyle, axisLine: { lineStyle: { color: '#cbd5e1' } } },
      yAxis: {
        type: 'value',
        min: 0,
        max: 100,
        axisLabel: { ...axisLabelStyle, formatter: '{value}%' },
        splitLine: splitLineStyle,
      },
      series: [
        {
          name: '缓存命中率',
          type: 'line',
          smooth: true,
          symbol: 'circle',
          symbolSize: 5,
          itemStyle: { color: '#0d9488' },
          lineStyle: { width: 2, color: '#0d9488' },
          areaStyle: { color: 'rgba(13, 148, 136, 0.14)' },
          data: buckets.map((b) => (b.prompt_tokens > 0 ? Math.min(100, Math.round((b.cached_tokens / b.prompt_tokens) * 100)) : 0)),
        },
      ],
    });
  }
}

function handleResize() {
  for (const c of charts) {
    if (c) c.resize();
  }
}

onMounted(async () => {
  await nextTick();
  renderCharts();
  window.addEventListener('resize', handleResize);
});

watch(
  () => props.history,
  async () => {
    await nextTick();
    renderCharts();
  },
  { deep: true }
);

onUnmounted(() => {
  window.removeEventListener('resize', handleResize);
  for (const c of charts) {
    if (c) c.dispose();
  }
  charts = [];
});
</script>

<template>
  <section class="mb-6">
    <div class="flex items-center justify-between mb-3.5">
      <div>
        <h2 class="text-sm font-semibold text-slate-700">遥测趋势分析</h2>
      </div>
    </div>

    <div class="grid grid-cols-1 md:grid-cols-2 gap-4">
      <div class="swiss-card p-4">
        <div class="flex items-center justify-between mb-2">
          <h3 class="text-sm font-semibold text-slate-800">Token 吞吐三维度</h3>
          <span class="text-xs text-slate-400">Tokens</span>
        </div>
        <div ref="throughputEl" class="w-full h-48" />
      </div>

      <div class="swiss-card p-4">
        <div class="flex items-center justify-between mb-2">
          <h3 class="text-sm font-semibold text-slate-800">首字延迟 (TTFT) & 生成速率 (TPS)</h3>
          <span class="text-xs text-slate-400">ms / t/s</span>
        </div>
        <div ref="latencyEl" class="w-full h-48" />
      </div>

      <div class="swiss-card p-4">
        <div class="flex items-center justify-between mb-2">
          <h3 class="text-sm font-semibold text-slate-800">请求量与异常分布</h3>
          <span class="text-xs text-slate-400">请求数</span>
        </div>
        <div ref="requestsEl" class="w-full h-48" />
      </div>

      <div class="swiss-card p-4">
        <div class="flex items-center justify-between mb-2">
          <h3 class="text-sm font-semibold text-slate-800">Prompt 缓存命中率</h3>
          <span class="text-xs text-slate-400">%</span>
        </div>
        <div ref="cacheEl" class="w-full h-48" />
      </div>
    </div>
  </section>
</template>
