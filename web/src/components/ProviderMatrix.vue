<script setup lang="ts">
import { computed } from 'vue';
import type { ProviderMetrics, ConnectivitySlot } from '../types/telemetry';
import { formatTokenHuman } from '../utils/format';
import Icons from './ui/Icons.vue';
import UiTooltip from './ui/UiTooltip.vue';

const props = defineProps<{
  providers?: Record<string, ProviderMetrics> | null;
  connectivity?: Record<string, ConnectivitySlot[]> | null;
}>();

const rows = computed(() => {
  if (!props.providers) return [];
  return Object.entries(props.providers).map(([key, item]) => {
    const prompt = item.prompt_tokens ?? 0;
    const cached = item.cached_tokens ?? 0;
    const hitRate = prompt > 0 ? Math.min(100, Math.round((cached / prompt) * 100)) : 0;
    const totalReq = item.total_requests ?? 0;
    const failedReq = item.failed_requests ?? 0;
    const errRate = totalReq > 0 ? ((failedReq / totalReq) * 100).toFixed(1) : '0.0';
    const slots: ConnectivitySlot[] =
      props.connectivity?.[key] ??
      (item.uptime_slots
        ? item.uptime_slots.map((status, idx) => ({
            timestamp: `T-${24 - idx}h`,
            status,
          }))
        : Array.from({ length: 24 }, (_, idx) => ({
            timestamp: `T-${24 - idx}h`,
            status: 'ok' as const,
            ttft_ms: item.avg_ttft_ms ?? 420,
          })));

    return {
      id: key,
      name: item.provider || key,
      totalReq,
      failedReq,
      errRate,
      prompt,
      completion: item.completion_tokens ?? 0,
      cached,
      total: item.total_tokens ?? prompt + (item.completion_tokens ?? 0),
      hitRate,
      ttft: item.avg_ttft_ms != null ? `${Math.round(item.avg_ttft_ms)} ms` : '--',
      tps: item.avg_tps != null ? `${Math.round(item.avg_tps)} t/s` : '--',
      slots,
    };
  });
});

function slotColor(slot: ConnectivitySlot): string {
  if (slot.status === 'error') return 'bg-rose-500';
  if (slot.status === 'degraded') return 'bg-amber-400';
  if (slot.status === 'empty') return 'bg-slate-200';
  if (slot.ttft_ms != null && slot.ttft_ms > 2500) return 'bg-amber-400';
  return 'bg-emerald-500';
}
</script>

<template>
  <section class="swiss-card p-5">
    <div class="flex items-center justify-between gap-3 pb-4 mb-3 border-b border-slate-200/60">
      <div class="flex items-center gap-2.5">
        <div class="w-8 h-8 rounded-lg bg-slate-900/5 flex items-center justify-center text-slate-700">
          <Icons name="server" size="16" />
        </div>
        <div>
          <h2 class="text-base font-bold text-slate-800 tracking-tight">上游服务商吞吐与连通性</h2>
          <p class="text-xs text-slate-500">按 Provider 聚合 24h TTFT 槽位、Token 吞吐与缓存命中率</p>
        </div>
      </div>
      <span class="text-xs text-slate-500 tabular-nums">{{ rows.length }} 服务商</span>
    </div>

    <div v-if="rows.length === 0" class="py-8 text-center text-sm text-slate-400">
      暂无上游服务商遥测数据
    </div>

    <div v-else class="overflow-x-auto">
      <table class="w-full text-left border-collapse">
        <thead>
          <tr class="text-xs text-slate-500 border-b border-slate-200/70">
            <th class="py-2.5 pr-4 font-semibold">Provider</th>
            <th class="py-2.5 px-3 font-semibold">24h 连通性 (TTFT)</th>
            <th class="py-2.5 px-3 font-semibold text-right">调用 / 故障</th>
            <th class="py-2.5 px-3 font-semibold text-right">输入 / 输出</th>
            <th class="py-2.5 px-3 font-semibold text-right">缓存命中</th>
            <th class="py-2.5 px-3 font-semibold text-right">平均 TTFT</th>
            <th class="py-2.5 pl-3 font-semibold text-right">平均 TPS</th>
          </tr>
        </thead>
        <tbody class="divide-y divide-slate-200/50 text-sm">
          <tr
            v-for="row in rows"
            :key="row.id"
            class="hover:bg-white/50 transition-colors"
          >
            <td class="py-3 pr-4">
              <span class="inline-flex items-center gap-2 font-semibold text-slate-900 text-[13px]">
                <span class="w-2 h-2 rounded-full bg-emerald-500 shrink-0" />
                {{ row.name }}
              </span>
            </td>
            <td class="py-3 px-3">
              <div class="flex items-center gap-[2px]">
                <UiTooltip
                  v-for="(slot, idx) in row.slots"
                  :key="`${row.id}-${idx}`"
                  :content="`${slot.timestamp} · ${slot.status.toUpperCase()}${slot.ttft_ms ? ` · TTFT ${Math.round(slot.ttft_ms)}ms` : ''}`"
                >
                  <span
                    class="inline-block w-[5px] h-4 rounded-[1px] transition-opacity hover:opacity-80"
                    :class="slotColor(slot)"
                  />
                </UiTooltip>
              </div>
            </td>
            <td class="py-3 px-3 text-right font-mono tabular-nums text-[13px] text-slate-800">
              {{ row.totalReq.toLocaleString() }}
              <span class="text-xs ml-1" :class="row.failedReq > 0 ? 'text-rose-600' : 'text-slate-400'">
                ({{ row.errRate }}%)
              </span>
            </td>
            <td class="py-3 px-3 text-right font-mono tabular-nums text-[13px] text-slate-700">
              <span>{{ formatTokenHuman(row.prompt) }}</span>
              <span class="text-slate-400 mx-1">/</span>
              <span>{{ formatTokenHuman(row.completion) }}</span>
            </td>
            <td class="py-3 px-3 text-right font-mono tabular-nums text-[13px]">
              <span class="font-semibold text-teal-700">{{ row.hitRate }}%</span>
              <span class="text-xs text-slate-400 ml-1">({{ formatTokenHuman(row.cached) }})</span>
            </td>
            <td class="py-3 px-3 text-right font-mono tabular-nums text-[13px] text-slate-700">
              {{ row.ttft }}
            </td>
            <td class="py-3 pl-3 text-right font-mono tabular-nums text-[13px] text-slate-700">
              {{ row.tps }}
            </td>
          </tr>
        </tbody>
      </table>
    </div>
  </section>
</template>
