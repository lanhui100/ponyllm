<script setup lang="ts">
import { computed } from 'vue';
import type { ConnectivitySlot } from '../types/telemetry';
import type { OverviewView } from '../types/admin';
import { formatUptime } from '../utils/format';
import UiTooltip from './ui/UiTooltip.vue';

const props = defineProps<{
  overview: OverviewView | null;
  slots: ConnectivitySlot[];
}>();

const availabilityPct = computed(() => {
  if (!props.slots.length) return '100.0%';
  const healthy = props.slots.filter((s) => s.status === 'ok' || s.status === 'degraded').length;
  return `${((healthy / props.slots.length) * 100).toFixed(1)}%`;
});

function barClass(slot: ConnectivitySlot): string {
  if (slot.status === 'error') return 'bg-rose-500';
  if (slot.status === 'degraded') return 'bg-amber-400';
  if (slot.status === 'empty') return 'bg-slate-200';
  return 'bg-emerald-500';
}
</script>

<template>
  <div class="swiss-card px-5 py-3.5 mb-6 flex flex-wrap items-center justify-between gap-4">
    <div class="flex items-center gap-3">
      <span class="inline-flex items-center gap-2 text-sm font-semibold text-slate-900">
        <span class="w-2.5 h-2.5 rounded-full bg-emerald-500 shadow-[0_0_0_3px_rgba(16,185,129,0.2)]" />
        网关运行正常
      </span>
      <span v-if="overview?.version" class="text-xs font-mono text-slate-600 bg-slate-900/[0.06] px-2 py-0.5 rounded-md tabular-nums">
        v{{ overview.version }}
      </span>
      <span v-if="overview" class="hidden md:inline text-xs text-slate-500">
        {{ overview.providers }} 服务商 · {{ overview.models }} 模型 · {{ overview.keys_active }}/{{ overview.keys_total }} 密钥就绪
      </span>
    </div>

    <div class="flex items-center gap-4">
      <div class="flex items-center gap-[3px]" aria-label="近 24 小时网关可用性条">
        <UiTooltip
          v-for="(slot, idx) in slots"
          :key="idx"
          :content="`${slot.timestamp}\n状态: ${slot.status === 'ok' ? '健康' : slot.status === 'degraded' ? '偏慢' : '异常'}${slot.ttft_ms ? `\nTTFT: ${Math.round(slot.ttft_ms)} ms` : ''}`"
        >
          <span
            class="inline-block w-[5px] h-[18px] rounded-[1px] transition-opacity hover:opacity-75"
            :class="barClass(slot)"
          />
        </UiTooltip>
      </div>
      <div class="text-xs text-slate-600 tabular-nums whitespace-nowrap">
        <span class="font-mono font-semibold text-emerald-700">{{ availabilityPct }}</span>
        <span v-if="overview?.uptime_secs" class="text-slate-400 ml-2">
          运行 <span class="font-mono">{{ formatUptime(overview.uptime_secs) }}</span>
        </span>
      </div>
    </div>
  </div>
</template>
