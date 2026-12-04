<script setup lang="ts">
import { ref, computed, onMounted } from 'vue';
import NavBar from '../components/NavBar.vue';
import FrameDrawer from '../components/FrameDrawer.vue';
import Icons from '../components/ui/Icons.vue';
import UiButton from '../components/ui/UiButton.vue';
import UiSegmentedControl from '../components/ui/UiSegmentedControl.vue';
import { useTelemetry } from '../composables/useTelemetry';
import { formatDateTime, formatTokenHuman } from '../utils/format';
import type { RecordedFrame } from '../types/telemetry';

const telemetry = useTelemetry();

const searchQuery = ref('');
const statusFilter = ref<'all' | 'ok' | 'err'>('all');
const selectedFrame = ref<RecordedFrame | null>(null);
const drawerOpen = ref(false);
const loading = ref(true);

const statusOptions = [
  { value: 'all', label: '全部' },
  { value: 'ok', label: '成功 (2xx)' },
  { value: 'err', label: '异常 (4xx/5xx)' },
];

const filteredFrames = computed(() => {
  const q = searchQuery.value.trim().toLowerCase();
  return telemetry.frames.value.filter((f) => {
    const code = f.status_code ?? 0;
    if (statusFilter.value === 'ok' && (code < 200 || code >= 400)) return false;
    if (statusFilter.value === 'err' && code >= 200 && code < 400) return false;
    if (!q) return true;
    return (
      f.request_id.toLowerCase().includes(q) ||
      (f.model || '').toLowerCase().includes(q) ||
      (f.provider || '').toLowerCase().includes(q) ||
      f.endpoint.toLowerCase().includes(q)
    );
  });
});

async function openFrame(frame: RecordedFrame) {
  selectedFrame.value = frame;
  drawerOpen.value = true;
  const full = await telemetry.fetchFrameDetail(frame.request_id);
  if (full) {
    selectedFrame.value = full;
  }
}

async function refreshFrames() {
  loading.value = true;
  try {
    await telemetry.fetchFrames(true);
  } finally {
    loading.value = false;
  }
}

onMounted(refreshFrames);
</script>

<template>
  <div class="min-h-screen flex flex-col">
    <NavBar />

    <main class="max-w-7xl w-full mx-auto px-4 sm:px-6 lg:px-8 py-6 flex-1">
      <div class="flex flex-wrap items-center justify-between gap-3 mb-5">
        <div>
          <h1 class="text-xl font-bold text-slate-900 tracking-tight">请求轨迹 (Flight Recorder)</h1>
          <p class="text-sm text-slate-500 mt-0.5">实时回溯网关转发帧、首字延迟、脱敏载荷与一键 cURL 复现</p>
        </div>
        <UiButton variant="secondary" size="sm" @click="refreshFrames">
          <Icons name="refresh" size="14" :class="loading ? 'animate-spin' : ''" />
          <span>刷新轨迹</span>
        </UiButton>
      </div>

      <div class="swiss-card p-4 mb-4 flex flex-wrap items-center justify-between gap-3">
        <div class="relative flex-1 min-w-[220px] max-w-md">
          <Icons name="search" size="15" class="text-slate-400 absolute left-3 top-1/2 -translate-y-1/2" />
          <input
            v-model="searchQuery"
            type="search"
            placeholder="搜索模型、Provider、端点或 Request ID..."
            aria-label="搜索轨迹记录"
            class="w-full pl-9 pr-3 py-1.5 rounded-lg border border-slate-200/90 bg-white/80 text-sm text-slate-900 focus:outline-hidden focus:ring-2 focus:ring-slate-900/15"
          />
        </div>

        <UiSegmentedControl
          :model-value="statusFilter"
          :options="statusOptions"
          aria-label="轨迹状态筛选"
          @update:model-value="statusFilter = $event as 'all' | 'ok' | 'err'"
        />
      </div>

      <div class="swiss-card overflow-hidden">
        <div class="overflow-x-auto">
          <table class="w-full text-left border-collapse">
            <thead>
              <tr class="text-xs text-slate-500 border-b border-slate-200/70 bg-white/40">
                <th class="py-3 pl-5 pr-3 font-semibold">时间</th>
                <th class="py-3 px-3 font-semibold">状态</th>
                <th class="py-3 px-3 font-semibold">模型 / 服务商</th>
                <th class="py-3 px-3 font-semibold">端点</th>
                <th class="py-3 px-3 font-semibold text-right">TTFT / 总耗时</th>
                <th class="py-3 pr-5 pl-3 font-semibold text-right">Tokens (输入/输出)</th>
              </tr>
            </thead>
            <tbody class="divide-y divide-slate-200/50 text-sm">
              <tr
                v-for="frame in filteredFrames"
                :key="frame.request_id"
                class="hover:bg-white/60 transition-colors cursor-pointer"
                @click="openFrame(frame)"
              >
                <td class="py-3 pl-5 pr-3 font-mono text-xs text-slate-500 whitespace-nowrap">
                  {{ formatDateTime(frame.timestamp) }}
                </td>
                <td class="py-3 px-3 whitespace-nowrap">
                  <span
                    class="inline-flex items-center px-2 py-0.5 rounded-md font-mono text-xs font-semibold tabular-nums"
                    :class="(frame.status_code ?? 0) < 400 ? 'bg-emerald-500/12 text-emerald-800' : 'bg-rose-500/12 text-rose-700'"
                  >
                    {{ frame.status_code ?? '--' }}
                  </span>
                </td>
                <td class="py-3 px-3">
                  <div class="font-semibold text-slate-900 text-[13px]">{{ frame.model || '--' }}</div>
                  <div class="text-xs text-slate-500">
                    <span>{{ frame.provider || '--' }}</span>
                    <span class="mx-1 text-slate-300" aria-hidden="true">·</span>
                    <span class="font-mono">{{ frame.key_id }}</span>
                  </div>
                </td>
                <td class="py-3 px-3 font-mono text-xs text-slate-600">{{ frame.endpoint }}</td>
                <td class="py-3 px-3 text-right font-mono text-xs tabular-nums whitespace-nowrap">
                  <span class="text-teal-700 font-medium">{{ frame.ttft_ms != null ? `${Math.round(frame.ttft_ms)}ms` : '--' }}</span>
                  <span class="text-slate-400 mx-1">/</span>
                  <span class="text-slate-800">{{ frame.latency_ms }}ms</span>
                </td>
                <td class="py-3 pr-5 pl-3 text-right font-mono text-xs tabular-nums text-slate-700 whitespace-nowrap">
                  {{ formatTokenHuman(frame.prompt_tokens ?? 0) }} / {{ formatTokenHuman(frame.completion_tokens ?? 0) }}
                </td>
              </tr>
              <tr v-if="!loading && filteredFrames.length === 0">
                <td colspan="6" class="py-10 text-center text-sm text-slate-400">
                  没有匹配筛选条件的轨迹记录
                </td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>
    </main>

    <FrameDrawer
      :frame="selectedFrame"
      :is-open="drawerOpen"
      @close="drawerOpen = false"
    />
  </div>
</template>
