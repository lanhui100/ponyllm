<script setup lang="ts">
import type { ConnectivityBarSeries } from '../types/telemetry';
import Icons from './ui/Icons.vue';
import UiButton from './ui/UiButton.vue';
import UiTooltip from './ui/UiTooltip.vue';
import UptimeBars from './ui/UptimeBars.vue';

defineProps<{
  health: 'ok' | 'down' | 'degraded' | 'unknown';
  transport?: 'sse' | 'polling' | 'offline';
  isDown: boolean;
  uptimeBars?: ConnectivityBarSeries;
  speed24h?: number;
}>();

const emit = defineEmits<{
  (e: 'retry'): void;
}>();
</script>

<template>
  <div
    class="flex flex-wrap items-center justify-between gap-4 px-5 py-3.5 rounded-2xl mb-6 transition-[color,background-color,border-color,box-shadow,transform,opacity] duration-200"
    :class="
      isDown
        ? 'bg-[var(--status-danger-bg)] text-[var(--status-danger-fg)] border border-[var(--status-danger-border)]'
        : 'swiss-card'
    "
  >
    <div class="flex flex-wrap items-center gap-4 text-[14px]">
      <!-- 克制脉冲指示点 -->
      <span class="relative flex h-2.5 w-2.5 items-center justify-center">
        <span
          v-if="health === 'ok'"
          class="animate-ping absolute inline-flex h-full w-full rounded-full bg-[var(--status-success-dot)] opacity-45"
        />
        <span
          class="relative inline-flex rounded-full h-2 w-2"
          :class="{
            'bg-[var(--status-success-dot)]': health === 'ok',
            'bg-[var(--status-warning-dot)]': health === 'degraded',
            'bg-[var(--status-danger-dot)]': health === 'down',
            'bg-[var(--text-muted)]': health === 'unknown',
          }"
        />
      </span>

      <div class="flex items-center gap-1.5">
        <span class="text-[var(--text-primary)] font-medium">网关状态</span>
        <UiTooltip
          content="展示最近 2 分钟的网关探测微柱（5s/柱，共24柱：绿色畅通、赭黄延迟、砖红异常），右侧展示最新耗时。"
          wrap
        >
          <button
            type="button"
            aria-label="网关状态说明"
            class="text-[var(--text-muted)] hover:text-[var(--text-primary)] transition-colors cursor-help inline-flex items-center"
          >
            <Icons name="info" size="14" />
          </button>
        </UiTooltip>
      </div>

      <!-- 24 柱状态图例 -->
      <div class="flex items-center">
        <UptimeBars
          :slots="uptimeBars?.slots"
          :slot-count="24"
          :latest-latency-ms="uptimeBars?.latest_latency_ms"
          :show-speed-24h="false"
          bar-height="h-4.5"
          flat
        />
      </div>
    </div>

    <div v-if="isDown" class="flex items-center gap-2.5">
      <span class="text-[13px] text-[var(--status-danger-fg)] font-medium">连接异常</span>
      <UiButton
        variant="destructive"
        size="sm"
        @click="emit('retry')"
      >
        <Icons name="refresh" size="14" />
        重试连接
      </UiButton>
    </div>
  </div>
</template>
