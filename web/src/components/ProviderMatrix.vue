<script setup lang="ts">
import { computed } from 'vue';
import type { ProviderFlowSnapshot } from '../types/telemetry';
import Icons from './ui/Icons.vue';
import UiTooltip from './ui/UiTooltip.vue';
import UptimeBars from './ui/UptimeBars.vue';

const props = withDefaults(
  defineProps<{
    providers: Record<string, ProviderFlowSnapshot> | undefined;
    range?: '24h' | '7d' | '30d' | 'all';
    providerTokens?: Record<string, number>;
    providerPromptTokens?: Record<string, number>;
    providerCompletionTokens?: Record<string, number>;
    providerCachedTokens?: Record<string, number>;
  }>(),
  {
    range: '24h',
  }
);

const emit = defineEmits<{
  (e: 'update:range', range: '24h' | '7d' | '30d' | 'all'): void;
}>();

const sortedProviders = computed(() => {
  if (!props.providers) return [];
  return Object.entries(props.providers)
    .map(([name, snapshot]) => ({ name, snapshot }))
    .sort((a, b) => a.name.localeCompare(b.name));
});

const rangeOptions: Array<{ key: '24h' | '7d' | '30d'; label: string }> = [
  { key: '24h', label: '24小时' },
  { key: '7d', label: '7天' },
  { key: '30d', label: '30天' },
];

const effectiveRange = computed(() => (props.range === 'all' ? '30d' : props.range));

const totalAllTokens = computed(() => {
  let sum = 0;
  if (props.providerTokens) {
    for (const v of Object.values(props.providerTokens)) {
      sum += v;
    }
  } else if (props.providers) {
    for (const p of Object.values(props.providers)) {
      sum += p.total_tokens || 0;
    }
  }
  return sum;
});

function getProviderTokens(name: string, p: ProviderFlowSnapshot): number {
  if (props.providerTokens && props.providerTokens[name] !== undefined) {
    return props.providerTokens[name];
  }
  return p.total_tokens || 0;
}

function getProviderPromptTokens(name: string, p: ProviderFlowSnapshot): number {
  if (props.providerPromptTokens && props.providerPromptTokens[name] !== undefined) {
    return props.providerPromptTokens[name];
  }
  return p.prompt_tokens || 0;
}

function getProviderCompletionTokens(name: string, p: ProviderFlowSnapshot): number {
  if (props.providerCompletionTokens && props.providerCompletionTokens[name] !== undefined) {
    return props.providerCompletionTokens[name];
  }
  return p.completion_tokens || 0;
}

function getProviderCachedTokens(name: string, p: ProviderFlowSnapshot): number {
  if (props.providerCachedTokens && props.providerCachedTokens[name] !== undefined) {
    return props.providerCachedTokens[name];
  }
  return p.cached_tokens || 0;
}

function getProviderCachedPercent(name: string, p: ProviderFlowSnapshot): string {
  const prompt = getProviderPromptTokens(name, p);
  const cached = getProviderCachedTokens(name, p);
  if (prompt <= 0) return '0%';
  const rate = Math.min(100, Math.round((cached / prompt) * 100));
  return `${rate}%`;
}

function formatTokens(n: number): string {
  if (n >= 1_000_000) return `${Math.round(n / 1_000_000)}M`;
  if (n >= 1_000) return `${Math.round(n / 1_000)}K`;
  return Math.round(n).toString();
}

function getProviderTtft(p: any): string {
  const val = p.avg_ttft_ms ?? p.ttft_ms;
  const hasCalls = (p.stream_count ?? 0) > 0 || (p.total_requests ?? 0) > 0;
  if (!hasCalls || val === undefined || val === null || val <= 0) return '--';
  return `${Math.round(val)} ms`;
}

function getProviderTps(p: any): string {
  const val = p.avg_tps ?? p.tps;
  const hasCalls = (p.stream_count ?? 0) > 0 || (p.total_requests ?? 0) > 0;
  if (!hasCalls || val === undefined || val === null || val <= 0) return '--';
  return `${Math.round(val)} t/s`;
}
</script>

<template>
  <div class="swiss-card p-6 mb-6 transition-[color,background-color,border-color,box-shadow,transform,opacity] duration-200">
    <!-- 头部区域：标题与周期 Switch -->
    <div class="flex flex-wrap items-center justify-between gap-3 pb-4 mb-4">
      <div class="flex items-center gap-2.5">
        <div class="flex items-center text-slate-900">
          <Icons name="server" size="16" />
        </div>
        <div>
          <div class="flex items-center gap-2">
            <h2 class="text-base font-bold text-slate-900 tracking-tight">提供商状态</h2>
            <UiTooltip
              content="展示各上游供应商最近调用的连通性微柱（每柱一次调用，最近40次；绿色 <5s 畅通、黄色 5~10s 延迟、橙色 10~60s 较慢、红色 ≥60s 或失败）、统计周期内的累计 Token 消耗与占比，以及平均首字延迟（TTFT）和平均生成速率（TPS）。数据经服务端持久化，重启后可恢复。"
              wrap
            >
              <button
                type="button"
                aria-label="提供商状态说明"
                class="text-slate-400 hover:text-slate-600 transition-colors cursor-help inline-flex items-center"
              >
                <Icons name="info" size="14" />
              </button>
            </UiTooltip>
          </div>
          <p class="text-[13px] text-slate-500">活跃上游节点的连通性微柱切片与吞吐概览</p>
        </div>
      </div>

      <!-- 24小时 / 7天 / 30天 Switch 选择器 -->
      <div class="segment-track inline-flex items-center">
          <button
            v-for="opt in rangeOptions"
            :key="opt.key"
            type="button"
            class="px-3.5 py-1.5 text-[13px] font-medium rounded-md transition-[color,background-color,border-color,box-shadow,transform,opacity] duration-150 cursor-pointer"
            :class="[
              effectiveRange === opt.key
                ? 'bg-white text-slate-950 font-semibold'
                : 'text-slate-600 hover:text-slate-900',
            ]"
          @click="emit('update:range', opt.key)"
        >
          {{ opt.label }}
        </button>
      </div>
    </div>

    <div v-if="!providers || Object.keys(providers).length === 0" class="text-sm text-slate-500 py-8 text-center">
      暂无活跃 Provider 节点数据
    </div>

    <div v-else class="overflow-x-auto">
      <table class="w-full text-left text-[14px]">
        <thead>
          <tr class="text-slate-500 font-medium text-[13px]">
            <th class="pb-3 pt-2 px-2 font-semibold whitespace-nowrap"><span class="inline-flex items-center gap-1.5"><Icons name="server" size="14" />提供商</span></th>
            <th class="pb-3 pt-2 font-semibold whitespace-nowrap"><span class="inline-flex items-center gap-1.5"><Icons name="activity" size="14" />连通性状态</span></th>
            <th class="pb-3 pt-2 font-semibold whitespace-nowrap"><span class="inline-flex items-center gap-1.5"><Icons name="arrow-down-left" size="14" />输入</span></th>
            <th class="pb-3 pt-2 font-semibold whitespace-nowrap"><span class="inline-flex items-center gap-1.5"><Icons name="arrow-up-right" size="14" />输出</span></th>
            <th class="pb-3 pt-2 font-semibold whitespace-nowrap"><span class="inline-flex items-center gap-1.5"><Icons name="database" size="14" />缓存命中</span></th>
            <th class="pb-3 pt-2 font-semibold whitespace-nowrap"><span class="inline-flex items-center gap-1.5"><Icons name="repeat" size="14" />调用次数</span></th>
            <th class="pb-3 pt-2 font-semibold whitespace-nowrap"><span class="inline-flex items-center gap-1.5"><Icons name="zap" size="14" />平均 TTFT</span></th>
            <th class="pb-3 pt-2 font-semibold whitespace-nowrap"><span class="inline-flex items-center gap-1.5"><Icons name="sparkles" size="14" />平均 TPS</span></th>
            <th class="pb-3 pt-2 px-2 font-semibold text-right whitespace-nowrap"><span class="inline-flex items-center gap-1.5 justify-end"><Icons name="warning" size="14" />错误数</span></th>
          </tr>
        </thead>
        <tbody>
          <tr
            v-for="{ name, snapshot: p } in sortedProviders"
            :key="name"
            class="hover:bg-white/70 transition-colors group"
          >
            <!-- Provider 名称 -->
            <td class="py-3.5 px-2 font-bold text-slate-900 whitespace-nowrap">
              <span class="text-slate-600 font-mono text-[13px] font-semibold">
                {{ name }}
              </span>
            </td>

            <!-- 柱状连续排列的连通性图例 (Uptime Bars, 5s/10s/60s 阈值) -->
            <td class="py-3.5 whitespace-nowrap">
              <UptimeBars
                :slots="p.uptime_bars?.slots"
                :latest-latency-ms="p.uptime_bars?.latest_latency_ms"
                :is-provider="true"
                :flat="true"
                bar-height="h-4"
              />
            </td>

            <!-- 输入 -->
            <td class="py-3.5 whitespace-nowrap">
              <span class="font-mono font-semibold text-slate-600">
                {{ formatTokens(getProviderPromptTokens(name, p)) }}
              </span>
            </td>

            <!-- 输出 -->
            <td class="py-3.5 whitespace-nowrap">
              <span class="font-mono font-semibold text-slate-600">
                {{ formatTokens(getProviderCompletionTokens(name, p)) }}
              </span>
            </td>

            <!-- 缓存命中 -->
            <td class="py-3.5 whitespace-nowrap">
              <div class="flex items-baseline gap-1.5">
                <span class="font-mono font-semibold text-slate-600">
                  {{ formatTokens(getProviderCachedTokens(name, p)) }}
                </span>
                <span
                  v-if="getProviderCachedTokens(name, p) > 0"
                  class="text-xs font-mono font-semibold text-slate-500"
                >
                  ({{ getProviderCachedPercent(name, p) }})
                </span>
              </div>
            </td>

            <!-- 调用次数 -->
            <td class="py-3.5 text-slate-600 font-mono text-[13px] whitespace-nowrap">
              {{ p.stream_count ?? 0 }}
            </td>

            <!-- 平均 TTFT -->
            <td class="py-3.5 text-slate-600 font-mono text-[13px] whitespace-nowrap">
              {{ getProviderTtft(p) }}
            </td>

            <!-- 平均 TPS -->
            <td class="py-3.5 text-slate-600 font-mono text-[13px] whitespace-nowrap">
              {{ getProviderTps(p) }}
            </td>

            <!-- 错误数 -->
            <td
              class="py-3.5 text-right font-mono text-[13px] font-semibold whitespace-nowrap text-rose-600"
            >
              {{ p.error_count ?? 0 }}
            </td>
          </tr>
        </tbody>
      </table>
    </div>
  </div>
</template>
