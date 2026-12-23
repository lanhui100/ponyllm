<script setup lang="ts">
import { computed, ref } from 'vue';
import type { ConnectivitySlot } from '../../types/telemetry';

const props = withDefaults(
  defineProps<{
    slots?: ConnectivitySlot[];
    slotCount?: number;
    latestLatencyMs?: number;
    showLatency?: boolean;
    barHeight?: string;
    speed24h?: number;
    showSpeed24h?: boolean;
    isProvider?: boolean;
    flat?: boolean;
  }>(),
  {
    slots: () => [],
    slotCount: 40,
    showLatency: true,
    barHeight: 'h-5',
    speed24h: undefined,
    showSpeed24h: true,
    isProvider: false,
    flat: false,
  }
);

const hoveredIdx = ref<number | null>(null);

const activeTooltipText = computed(() => {
  if (hoveredIdx.value === null) return '';
  const slot = normalizedSlots.value[hoveredIdx.value];
  return slot ? getSlotTooltip(slot) : '';
});

const normalizedSlots = computed<ConnectivitySlot[]>(() => {
  const count = props.slotCount;
  const input = props.slots || [];
  if (input.length >= count) {
    return input.slice(-count);
  }
  const paddingCount = count - input.length;
  const stepMs = count <= 24 ? 5000 : count <= 28 ? 5000 : 1500;
  const padding: ConnectivitySlot[] = Array.from({ length: paddingCount }, (_, i) => ({
    timestamp_ms: Date.now() - (paddingCount - i) * stepMs,
    status: 'empty',
  }));
  return [...padding, ...input];
});

const hasValidLatency = computed(() => {
  return typeof props.latestLatencyMs === 'number' && !isNaN(props.latestLatencyMs) && props.latestLatencyMs >= 0;
});

const hasValidSpeed24h = computed(() => {
  return typeof props.speed24h === 'number' && !isNaN(props.speed24h) && props.speed24h >= 0;
});

const latencyClasses = computed(() => {
  if (!hasValidLatency.value) {
    const chip = props.flat ? '' : 'px-2.5 py-0.5 rounded-md';
    return [chip, 'text-[var(--text-muted)]', props.flat ? '' : 'bg-[var(--surface-inset)]'];
  }
  const ms = props.latestLatencyMs!;
  let thresholdColor = 'text-[var(--status-success-fg)]';
  let bgColor = 'bg-[var(--status-success-bg)]';

  if (props.isProvider) {
    if (ms < 5000) {
      thresholdColor = 'text-[var(--status-success-fg)]';
      bgColor = 'bg-[var(--status-success-bg)]';
    } else if (ms < 10000) {
      thresholdColor = 'text-[var(--status-warning-fg)]';
      bgColor = 'bg-[var(--status-warning-bg)]';
    } else if (ms < 60000) {
      thresholdColor = 'text-[var(--accent-primary)]';
      bgColor = 'bg-[var(--brand-50)]';
    } else {
      thresholdColor = 'text-[var(--status-danger-fg)]';
      bgColor = 'bg-[var(--status-danger-bg)]';
    }
  } else {
    if (ms < 300) {
      thresholdColor = 'text-[var(--status-success-fg)]';
      bgColor = 'bg-[var(--status-success-bg)]';
    } else if (ms < 1000) {
      thresholdColor = 'text-[var(--status-warning-fg)]';
      bgColor = 'bg-[var(--status-warning-bg)]';
    } else {
      thresholdColor = 'text-[var(--status-danger-fg)]';
      bgColor = 'bg-[var(--status-danger-bg)]';
    }
  }

  const chip = props.flat ? '' : 'px-2.5 py-0.5 rounded-md';
  return [chip, thresholdColor, props.flat ? '' : bgColor];
});

function formatTime(ts: number): string {
  const d = new Date(ts);
  return `${d.getHours().toString().padStart(2, '0')}:${d.getMinutes().toString().padStart(2, '0')}:${d.getSeconds().toString().padStart(2, '0')}`;
}

function getSlotTooltip(slot: ConnectivitySlot): string {
  const time = formatTime(slot.timestamp_ms);
  if (slot.status === 'empty') return `${time} · 无调用数据`;
  const lat = typeof slot.latency_ms === 'number' && !isNaN(slot.latency_ms) ? `${slot.latency_ms.toFixed(1)} ms` : '--';
  const speed = typeof slot.tps === 'number' && !isNaN(slot.tps) && slot.tps >= 0 ? ` · ${Math.round(slot.tps)} t/s` : '';
  const statusLabel = props.isProvider
    ? slot.status === 'ok'
      ? '首字响应及时 (<5s)'
      : slot.status === 'degraded'
      ? '首字响应一般 (5~10s)'
      : slot.status === 'slow'
      ? '首字响应较慢 (10~60s)'
      : '首字响应超时/服务异常 (≥60s 或异常)'
    : slot.status === 'ok'
    ? '响应及时 (<300ms)'
    : slot.status === 'degraded'
    ? '响应一般 (300~1000ms)'
    : '响应超时/异常 (≥1000ms 或服务断开)';
  return `${time} · ${lat}${speed} · ${statusLabel}`;
}
</script>

<template>
  <div class="inline-flex items-center gap-2.5 shrink-0">
    <!-- 连续排列的微型状态柱 + 零延迟即时浮层提示 -->
    <div
      class="relative flex items-center flex-nowrap shrink-0"
      :class="slotCount <= 10 ? 'gap-1' : 'gap-[2px]'"
      @mouseleave="hoveredIdx = null"
    >
      <div
        v-if="activeTooltipText"
        role="tooltip"
        data-testid="uptime-instant-tooltip"
        class="pointer-events-none absolute bottom-full left-1/2 -translate-x-1/2 mb-2 z-40 whitespace-nowrap rounded-lg bg-[var(--raw-neutral-900)] px-2.5 py-1 text-[11px] font-mono text-white shadow-lg ring-1 ring-white/10"
      >
        {{ activeTooltipText }}
      </div>
      <div
        v-for="(slot, idx) in normalizedSlots"
        :key="idx"
        data-testid="uptime-bar"
        :data-status="slot.status"
        :title="getSlotTooltip(slot)"
        tabindex="0"
        class="shrink-0 transition-[background-color,opacity,transform,filter] duration-150 cursor-pointer focus:outline-none focus-visible:ring-1 focus-visible:ring-[var(--focus-ring)]"
        @mouseenter="hoveredIdx = idx"
        @focus="hoveredIdx = idx"
        @blur="hoveredIdx = null"
        :class="[
          barHeight,
          'w-1 rounded-xs',
          slot.status === 'ok'
            ? 'bg-[var(--status-success-dot)] hover:scale-y-125 hover:brightness-110'
            : slot.status === 'degraded'
            ? 'bg-[var(--status-warning-dot)] hover:scale-y-125 hover:brightness-110'
            : slot.status === 'slow'
            ? 'bg-[var(--accent-primary)] hover:scale-y-125 hover:brightness-110'
            : slot.status === 'down'
            ? 'bg-[var(--status-danger-dot)] hover:scale-y-125 hover:brightness-110'
            : 'bg-[var(--surface-track)] hover:bg-[var(--text-muted)]',
        ]"
      />
    </div>

    <!-- 最新耗时指示 -->
    <div
      v-if="showLatency"
      data-testid="latest-latency"
      class="text-[13px] font-mono font-medium tabular-nums"
      :class="[latencyClasses, isProvider ? 'w-[8ch] text-right' : '']"
    >
      {{ hasValidLatency ? `${isProvider ? Math.round(latestLatencyMs!) : latestLatencyMs!.toFixed(1)} ms` : '--' }}
    </div>

    <!-- 24 小时平均速度指示 (t/s) -->
    <div
      v-if="showSpeed24h && speed24h !== undefined"
      data-testid="speed-24h"
      class="text-[13px] font-mono font-medium inline-flex items-center gap-1.5 text-[var(--text-secondary)]"
      :class="!flat && 'px-2.5 py-0.5 rounded-md bg-[var(--surface-inset)]'"
      :title="`24小时平均速度: ${hasValidSpeed24h ? Math.round(speed24h!) : '--'} t/s`"
    >
      <span class="text-xs text-[var(--text-muted)] font-sans font-semibold">24h</span>
      <span>{{ hasValidSpeed24h ? `${Math.round(speed24h!)} t/s` : '-- t/s' }}</span>
    </div>
  </div>
</template>
