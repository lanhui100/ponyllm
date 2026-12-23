<script setup lang="ts">
import { computed } from 'vue';
import type { MetricsSummary, TimeseriesHistoryResponse } from '../types/telemetry';
import type { TelemetryPoint } from '../composables/useTelemetry';
import Icons from './ui/Icons.vue';
import UiSegmentedControl from './ui/UiSegmentedControl.vue';
import UiTooltip from './ui/UiTooltip.vue';

const props = defineProps<{
  metrics: MetricsSummary | null;
  latestPoint?: TelemetryPoint;
  range?: '24h' | '7d' | '30d' | 'all';
  historyData?: TimeseriesHistoryResponse | null;
  loading?: boolean;
}>();

const emit = defineEmits<{
  (e: 'update:range', range: '24h' | '7d' | '30d' | 'all'): void;
}>();

const rangeOptions: Array<{ key: '24h' | '7d' | '30d' | 'all'; label: string }> = [
  { key: '24h', label: '今日 (24h)' },
  { key: '7d', label: '7天' },
  { key: '30d', label: '当月 (30d)' },
  { key: 'all', label: '全部' },
];

const isAllTime = computed(() => (props.range ?? '24h') === 'all');

const totalRequests = computed(() => {
  if (isAllTime.value || !props.historyData) {
    return props.metrics?.total_requests ?? 0;
  }
  return props.historyData.total_requests ?? 0;
});

const failedRequests = computed(() => {
  if (isAllTime.value || !props.historyData) {
    return props.metrics?.failed_requests ?? 0;
  }
  return props.historyData.failed_requests ?? 0;
});

const successfulRequests = computed(() => {
  if (isAllTime.value || !props.historyData) {
    return props.metrics?.successful_requests ?? 0;
  }
  const total = totalRequests.value;
  const failed = failedRequests.value;
  return Math.max(0, total - failed);
});

function formatTokensInt(n: number): string {
  if (n >= 1_000_000) return `${Math.round(n / 1_000_000)}M`;
  if (n >= 1_000) return `${Math.round(n / 1_000)}K`;
  return Math.round(n).toString();
}

const completionTokens = computed(() => {
  if (isAllTime.value || !props.historyData) {
    return props.metrics?.completion_tokens ?? 0;
  }
  return props.historyData.completion_tokens ?? 0;
});

const promptTokens = computed(() => {
  if (isAllTime.value || !props.historyData) {
    return props.metrics?.prompt_tokens ?? 0;
  }
  return props.historyData.prompt_tokens ?? 0;
});

const cachedTokens = computed(() => {
  if (isAllTime.value || !props.historyData) {
    return props.metrics?.cached_tokens ?? 0;
  }
  return props.historyData.cached_tokens ?? 0;
});

const totalTokens = computed(() => {
  if (isAllTime.value || !props.historyData) {
    return props.metrics?.total_tokens ?? 0;
  }
  return props.historyData.total_tokens ?? 0;
});

const cacheHitRate = computed(() => {
  const prompt = promptTokens.value;
  const cached = cachedTokens.value;
  if (prompt <= 0) return '0%';
  const rate = Math.min(100, Math.round((cached / prompt) * 100));
  return `${rate}%`;
});

const ttft = computed(() => {
  if (isAllTime.value) {
    const v = props.metrics?.stream?.avg_ttft_ms;
    return v !== undefined && v !== null && v > 0 ? `${Math.round(v)} ms` : '--';
  }
  // 选定周期下，优先展示后端在流式中按请求统计的真实平均 TTFT
  const histTtft = props.historyData?.avg_ttft_ms;
  if (histTtft !== undefined && histTtft !== null && histTtft > 0) {
    return `${Math.round(histTtft)} ms`;
  }
  // 若历史桶未单独记录 ttft（如老版本桶），优雅回退到全局 ttft
  const fallback = props.metrics?.stream?.avg_ttft_ms;
  return fallback !== undefined && fallback !== null && fallback > 0 ? `${Math.round(fallback)} ms` : '--';
});

const avgTps = computed(() => {
  if (isAllTime.value) {
    const v = props.metrics?.stream?.avg_tps;
    return v !== undefined && v !== null && v > 0 ? `${Math.round(v)} t/s` : '--';
  }
  // 选定周期下，优先读取后端在该时间段内聚合的真实生成速率
  const histTps = props.historyData?.avg_tps;
  if (histTps !== undefined && histTps !== null && histTps > 0) {
    return `${Math.round(histTps)} t/s`;
  }
  // 若无或无请求活跃，优雅回退到全局流式 tps
  const fallback = props.metrics?.stream?.avg_tps;
  return fallback !== undefined && fallback !== null && fallback > 0 ? `${Math.round(fallback)} t/s` : '--';
});

const errorRate = computed(() => {
  const total = totalRequests.value;
  if (total === 0) return '0.0%';
  const failed = failedRequests.value;
  const rate = (failed / total) * 100;
  return `${rate.toFixed(1)}%`;
});
</script>

<template>
  <div class="mb-6">
    <!-- 头部周期选择切片 -->
    <div class="flex flex-wrap items-center justify-between gap-3 mb-3.5">
      <div class="flex items-center gap-2">
        <span class="text-[13px] font-semibold text-[var(--text-secondary)]">核心指标概览</span>
      </div>
      <UiSegmentedControl
        :model-value="range ?? '24h'"
        :options="rangeOptions.map((o) => ({ value: o.key, label: o.label }))"
        aria-label="统计时间周期"
        @update:model-value="emit('update:range', $event as '24h' | '7d' | '30d' | 'all')"
      />
    </div>

    <div
      class="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-5 gap-4 transition-opacity duration-[var(--dur-smooth)] ease-[var(--ease-out-expo)]"
      :class="{ 'opacity-60 pointer-events-none': loading }"
    >
      <!-- 1. 调用次数 -->
      <div class="swiss-card p-5 transition-[border-color,box-shadow] duration-[var(--dur-snappy)] ease-[var(--ease-out-expo)] hover:border-[var(--border-strong)]">
        <div class="flex items-center justify-between text-[13px] text-[var(--text-muted)] mb-2.5">
          <span class="font-semibold text-[var(--text-secondary)] inline-flex items-center gap-1.5">
            <Icons name="activity" size="16" class="text-[var(--text-secondary)]" />
            调用次数
          </span>
        </div>
        <div class="text-3xl font-bold tracking-tight text-[var(--text-primary)] mb-1 font-mono tabular-nums">
          {{ totalRequests.toLocaleString() }}
        </div>
        <div class="text-[13px] text-[var(--text-muted)] font-medium">
          成功调用: <span class="font-mono tabular-nums text-[var(--text-secondary)]">{{ successfulRequests.toLocaleString() }} 次</span>
        </div>
      </div>

      <!-- 2. Token 输入量 (主数字为输入 Tokens，下方为输出与缓存命中) -->
      <div class="swiss-card p-5 transition-[border-color,box-shadow] duration-[var(--dur-snappy)] ease-[var(--ease-out-expo)] hover:border-[var(--border-strong)]">
        <div class="flex items-center justify-between text-[13px] text-[var(--text-muted)] mb-1.5">
          <span class="font-semibold text-[var(--text-secondary)] inline-flex items-center gap-1.5">
            <Icons name="layers" size="16" class="text-[var(--text-secondary)]" />
            Token 输入量
          </span>
        </div>
        <div class="text-3xl font-bold tracking-tight text-[var(--text-primary)] mb-1.5 flex items-baseline gap-1.5 font-mono tabular-nums" :title="`${promptTokens.toLocaleString()} tok`">
          {{ formatTokensInt(promptTokens) }}
          <span class="text-sm font-normal text-[var(--text-muted)] font-sans">tok</span>
        </div>
        <div class="text-[12px] text-[var(--text-secondary)] font-medium flex flex-wrap items-center gap-x-2.5 gap-y-1" :title="`输出: ${completionTokens.toLocaleString()} · 缓存: ${cachedTokens.toLocaleString()} (${cacheHitRate})`">
          <span class="inline-flex items-center gap-1 font-mono tabular-nums text-[var(--text-secondary)] whitespace-nowrap shrink-0" :aria-label="`输出 ${completionTokens.toLocaleString()}`">
            <Icons name="arrow-up-right" size="12" class="text-[var(--accent-primary)] shrink-0" />
            <span>输出 {{ formatTokensInt(completionTokens) }}</span>
          </span>
          <span class="inline-flex items-center gap-1 font-mono tabular-nums text-[var(--text-secondary)] whitespace-nowrap shrink-0" :aria-label="`缓存 ${cachedTokens.toLocaleString()}，命中率 ${cacheHitRate}`">
            <Icons name="database" size="12" class="text-[var(--accent-secondary)] shrink-0" />
            <span>缓存 {{ formatTokensInt(cachedTokens) }}</span>
            <span class="text-[11px] text-[var(--text-muted)]">({{ cacheHitRate }})</span>
          </span>
        </div>
      </div>

      <!-- 3. 延迟 -->
      <div class="swiss-card p-5 transition-[border-color,box-shadow] duration-[var(--dur-snappy)] ease-[var(--ease-out-expo)] hover:border-[var(--border-strong)]">
        <div class="flex items-center justify-between text-[13px] text-[var(--text-muted)] mb-2.5">
          <span class="font-semibold text-[var(--text-secondary)] inline-flex items-center gap-1.5">
            <Icons name="zap" size="16" class="text-[var(--text-secondary)]" />
            首字延迟
          </span>
          <UiTooltip content="Time To First Token：发起请求到收到首个流式 Token 的平均耗时。" wrap>
            <button
              type="button"
              aria-label="首字延迟说明"
              class="text-[var(--text-muted)] hover:text-[var(--text-primary)] transition-colors cursor-help inline-flex items-center"
            >
              <Icons name="info" size="13" />
            </button>
          </UiTooltip>
        </div>
        <div class="text-3xl font-bold tracking-tight text-[var(--text-primary)] mb-1 font-mono tabular-nums">
          {{ ttft }}
        </div>
        <div class="text-[13px] text-[var(--text-muted)] font-medium font-mono">
          TTFT
        </div>
      </div>

      <!-- 4. 速率 -->
      <div class="swiss-card p-5 transition-[border-color,box-shadow] duration-[var(--dur-snappy)] ease-[var(--ease-out-expo)] hover:border-[var(--border-strong)]">
        <div class="flex items-center justify-between text-[13px] text-[var(--text-muted)] mb-2.5">
          <span class="font-semibold text-[var(--text-secondary)] inline-flex items-center gap-1.5">
            <Icons name="sparkles" size="16" class="text-[var(--text-secondary)]" />
            生成速率
          </span>
          <UiTooltip content="Tokens Per Second：流式输出阶段的平均每秒生成 Token 数。" wrap>
            <button
              type="button"
              aria-label="生成速率说明"
              class="text-[var(--text-muted)] hover:text-[var(--text-primary)] transition-colors cursor-help inline-flex items-center"
            >
              <Icons name="info" size="13" />
            </button>
          </UiTooltip>
        </div>
        <div class="text-3xl font-bold tracking-tight text-[var(--text-primary)] mb-1 font-mono tabular-nums">
          {{ avgTps }}
        </div>
        <div class="text-[13px] text-[var(--text-muted)] font-medium font-mono">
          TPS
        </div>
      </div>

      <!-- 5. 故障率 -->
      <div class="swiss-card p-5 transition-[border-color,box-shadow] duration-[var(--dur-snappy)] ease-[var(--ease-out-expo)] hover:border-[var(--border-strong)]">
        <div class="flex items-center justify-between text-[13px] text-[var(--text-muted)] mb-2.5">
          <span class="font-semibold text-[var(--text-secondary)] inline-flex items-center gap-1.5">
            <Icons name="warning" size="15" class="text-[var(--text-secondary)]" />
            故障率
          </span>
        </div>
        <div
          class="text-3xl font-bold tracking-tight mb-1 font-mono tabular-nums"
          :class="errorRate !== '0.0%' ? 'text-[var(--status-danger-fg)]' : 'text-[var(--text-primary)]'"
        >
          {{ errorRate }}
        </div>
        <div class="text-[13px] text-[var(--text-muted)] font-medium">
          失败请求: <span class="font-mono tabular-nums" :class="failedRequests > 0 ? 'text-[var(--status-danger-fg)]' : 'text-[var(--text-secondary)]'">{{ failedRequests.toLocaleString() }} 次</span>
        </div>
      </div>
    </div>
  </div>
</template>
