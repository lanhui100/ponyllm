<script setup lang="ts">
import { ref, computed, watch, onMounted, onUnmounted, nextTick } from 'vue';
import NavBar from '../components/NavBar.vue';
import UiPageHeader from '../components/ui/UiPageHeader.vue';
import UiEmptyState from '../components/ui/UiEmptyState.vue';
import FrameDrawer from '../components/FrameDrawer.vue';
import RecorderSkeleton from '../components/RecorderSkeleton.vue';
import Icons from '../components/ui/Icons.vue';
import UiButton from '../components/ui/UiButton.vue';
import UiTooltip from '../components/ui/UiTooltip.vue';
import type { RecordedFrame } from '../types/telemetry';
import { maskKey } from '../utils/scrub';
import { formatDateTime, formatMsInt } from '../utils/format';
import { useSessionStore } from '../stores/session';
import { onStopPolling } from '../router';

const frames = ref<RecordedFrame[]>([]);
const loading = ref(false);
/** 首屏是否已完成过一次拉取：区分首屏骨架与 2s 轮询，避免轮询闪烁。 */
const hasLoadedOnce = ref(false);
const selectedFrameKey = ref<string | null>(null);
const fullFrameCache = new Map<string, RecordedFrame>();
const activeFrame = ref<RecordedFrame | null>(null);

function frameKey(frame: RecordedFrame): string {
  return `${frame.request_id}#${frame.attempt ?? 'final'}`;
}

function isErrorFrame(frame: RecordedFrame): boolean {
  return Boolean(frame.error) || frame.status_code === undefined || frame.status_code === null || frame.status_code >= 400;
}
const isDrawerOpen = ref(false);
// H3: 只读部署下全文帧被门控（404 telemetry_full_disabled）时的显式提示。
const fullDisabledNotice = ref<string | null>(null);

const filterEndpoint = ref('');
const filterStatus = ref('all');
const filterProvider = ref('all');

// 分页状态
const currentPage = ref(1);
const pageSize = ref(20);
const pageSizeOptions = [20, 50, 100];

const tableContainerRef = ref<HTMLDivElement | null>(null);
const listRowsRef = ref<HTMLTableRowElement[]>([]);

let pollTimer: ReturnType<typeof setInterval> | null = null;
let unregisterStop: (() => void) | null = null;

function getAuthHeaders(): HeadersInit {
  const session = useSessionStore();
  const headers: Record<string, string> = {};
  if (session.token) {
    headers.Authorization = `Bearer ${session.token.trim()}`;
  }
  return headers;
}

async function fetchFrames() {
  loading.value = true;
  try {
    // 列表模式默认拉取极轻量摘要（不带超大 request/response snippet），瞬时秒开
    const res = await fetch('/v1/telemetry/recorder', {
      headers: getAuthHeaders(),
    });
    if (res.ok) {
      const data = (await res.json()) as RecordedFrame[];
      const reversed = data.slice().reverse();
      const liveKeys = new Set<string>();
      frames.value = reversed.map((item) => {
        const key = frameKey(item);
        liveKeys.add(key);
        const cached = fullFrameCache.get(key);
        if (cached && !item.request_snippet && !item.response_snippet) {
          return {
            ...item,
            request_snippet: cached.request_snippet,
            response_snippet: cached.response_snippet,
          };
        }
        return item;
      });
      for (const cachedKey of Array.from(fullFrameCache.keys())) {
        if (!liveKeys.has(cachedKey)) {
          fullFrameCache.delete(cachedKey);
        }
      }
    }
  } catch {
    // network or backend failure
  } finally {
    loading.value = false;
    hasLoadedOnce.value = true;
  }
}

// 动态提取已知 provider 列表
const availableProviders = computed(() => {
  const set = new Set<string>();
  for (const f of frames.value) {
    if (f.provider) {
      set.add(f.provider);
    }
  }
  return Array.from(set);
});

const filteredFrames = computed(() => {
  return frames.value.filter((f) => {
    if (filterEndpoint.value && !f.endpoint.toLowerCase().includes(filterEndpoint.value.toLowerCase())) {
      return false;
    }
    if (filterProvider.value !== 'all' && (f.provider || 'unknown') !== filterProvider.value) {
      return false;
    }
    if (filterStatus.value !== 'all') {
      const code = f.status_code ?? 0;
      if (filterStatus.value === '2xx' && (code < 200 || code >= 300 || Boolean(f.error))) return false;
      if (filterStatus.value === '4xx' && (code < 400 || code >= 500)) return false;
      if (filterStatus.value === '5xx' && (code < 500 || code >= 600)) return false;
      if (filterStatus.value === 'error' && !isErrorFrame(f)) return false;
    }
    return true;
  });
});

const totalPages = computed(() => Math.max(1, Math.ceil(filteredFrames.value.length / pageSize.value)));

const paginatedFrames = computed(() => {
  const start = (currentPage.value - 1) * pageSize.value;
  return filteredFrames.value.slice(start, start + pageSize.value);
});

const selectedIndex = computed(() => {
  if (!selectedFrameKey.value) return -1;
  return paginatedFrames.value.findIndex((f) => frameKey(f) === selectedFrameKey.value);
});

watch([filteredFrames, pageSize], () => {
  if (currentPage.value > totalPages.value) {
    currentPage.value = totalPages.value;
  }
  if (currentPage.value < 1) {
    currentPage.value = 1;
  }
});

watch([filterEndpoint, filterStatus, filterProvider, pageSize], () => {
  selectedFrameKey.value = null;
});

async function openFrame(frame: RecordedFrame, _idx: number) {
  const key = frameKey(frame);
  selectedFrameKey.value = key;
  activeFrame.value = frame;
  isDrawerOpen.value = true;
  fullDisabledNotice.value = null;

  if (!frame.request_snippet && !frame.response_snippet) {
    try {
      const attemptQuery =
        frame.attempt !== undefined && frame.attempt !== null
          ? `?attempt=${encodeURIComponent(String(frame.attempt))}`
          : '';
      const res = await fetch(
        `/v1/telemetry/recorder/${encodeURIComponent(frame.request_id)}${attemptQuery}`,
        {
          headers: getAuthHeaders(),
        },
      );
      if (res.ok) {
        const full = (await res.json()) as RecordedFrame;
        fullFrameCache.set(key, full);
        if (activeFrame.value && frameKey(activeFrame.value) === key) {
          activeFrame.value = full;
        }
        const listIdx = frames.value.findIndex((f) => frameKey(f) === key);
        if (listIdx !== -1) {
          frames.value[listIdx] = full;
        }
      } else if (res.status === 404) {
        const errBody = (await res.json().catch(() => ({}))) as { error?: { code?: string } };
        if (errBody?.error?.code === 'telemetry_full_disabled') {
          fullDisabledNotice.value =
            '当前为只读部署，全文帧已禁用：仅展示摘要。如需取证全文，请在服务端显式开启 admin 写操作。';
        } else {
          fullDisabledNotice.value =
            '未找到该帧的完整载荷（可能已被内存环形缓冲淘汰，或在多副本部署下请求路由到了其他实例）。';
        }
      } else if (res.status === 403) {
        fullDisabledNotice.value =
          '当前账号权限不足，无法查看完整请求/响应载荷（需要 admin 权限）。';
      }
    } catch {
      // 容错保留原有摘要
    }
  }
}

function closeDrawer() {
  isDrawerOpen.value = false;
}

function changePage(page: number) {
  if (page < 1 || page > totalPages.value || page === currentPage.value) return;
  currentPage.value = page;
  selectedFrameKey.value = null;
  if (tableContainerRef.value) {
    tableContainerRef.value.scrollTop = 0;
  }
}

function scrollToSelectedRow(index: number) {
  nextTick(() => {
    const rowEl = listRowsRef.value[index];
    if (rowEl && tableContainerRef.value) {
      const container = tableContainerRef.value;
      const rowTop = rowEl.offsetTop;
      const rowBottom = rowTop + rowEl.offsetHeight;
      const viewTop = container.scrollTop;
      const viewBottom = viewTop + container.clientHeight;

      if (rowTop < viewTop) {
        container.scrollTop = rowTop;
      } else if (rowBottom > viewBottom) {
        container.scrollTop = rowBottom - container.clientHeight;
      }
    }
  });
}

function handleKeyDown(e: KeyboardEvent) {
  // 忽略系统修饰组合键 (如 Ctrl+Up, Cmd+Down)
  if (e.ctrlKey || e.metaKey || e.altKey) {
    return;
  }

  // 抽屉展开时挂起快捷键，防止穿透
  if (isDrawerOpen.value) {
    return;
  }

  // 输入框或选择器聚焦时，不劫持上下键
  if (['INPUT', 'SELECT', 'TEXTAREA'].includes((e.target as HTMLElement)?.tagName)) {
    return;
  }

  const list = paginatedFrames.value;
  if (list.length === 0) return;

  if (e.key === 'ArrowDown') {
    e.preventDefault();
    let nextIdx = selectedIndex.value;
    if (nextIdx < list.length - 1) {
      nextIdx += 1;
      selectedFrameKey.value = frameKey(list[nextIdx]);
    } else if (currentPage.value < totalPages.value) {
      currentPage.value += 1;
      const nextList = paginatedFrames.value;
      nextIdx = 0;
      selectedFrameKey.value = nextList[0] ? frameKey(nextList[0]) : null;
    }
    if (nextIdx >= 0) scrollToSelectedRow(nextIdx);
  } else if (e.key === 'ArrowUp') {
    e.preventDefault();
    let nextIdx = selectedIndex.value;
    if (nextIdx > 0) {
      nextIdx -= 1;
      selectedFrameKey.value = frameKey(list[nextIdx]);
    } else if (nextIdx === 0 && currentPage.value > 1) {
      currentPage.value -= 1;
      const prevList = paginatedFrames.value;
      nextIdx = Math.max(0, prevList.length - 1);
      selectedFrameKey.value = prevList[nextIdx] ? frameKey(prevList[nextIdx]) : null;
    } else if (nextIdx === -1) {
      nextIdx = 0;
      selectedFrameKey.value = frameKey(list[0]);
    }
    if (nextIdx >= 0) scrollToSelectedRow(nextIdx);
  } else if (e.key === 'Enter') {
    if (selectedIndex.value >= 0 && selectedIndex.value < list.length) {
      e.preventDefault();
      openFrame(list[selectedIndex.value], selectedIndex.value);
    }
  }
}

onMounted(() => {
  void fetchFrames();
  pollTimer = setInterval(() => {
    if (typeof document !== 'undefined' && document.visibilityState === 'hidden') return;
    void fetchFrames();
  }, 2000);

  unregisterStop = onStopPolling(() => {
    if (pollTimer) {
      clearInterval(pollTimer);
      pollTimer = null;
    }
  });

  window.addEventListener('keydown', handleKeyDown);
});

onUnmounted(() => {
  if (pollTimer) {
    clearInterval(pollTimer);
    pollTimer = null;
  }
  unregisterStop?.();
  window.removeEventListener('keydown', handleKeyDown);
});
</script>

<template>
  <div class="min-h-screen flex flex-col bg-transparent text-[var(--text-primary)]">
    <NavBar />

    <main class="flex-1 min-h-0 w-full max-w-[1536px] mx-auto px-4 sm:px-6 lg:px-8 py-7 flex flex-col">
      <!-- 页面头部：统一使用 UiPageHeader 并展示轻量化键盘导航提示 -->
      <UiPageHeader
        title="轨迹"
        description="单实例实时内存环形缓冲轨迹（默认最近 100 帧）"
        class="mb-5! shrink-0"
      >
        <template #badge>
          <span class="hidden sm:inline-flex items-center gap-1.5 text-[11px] text-[var(--text-muted)] font-normal">
            <kbd class="px-1.5 py-0.5 rounded bg-[var(--surface-elevated)] border border-[var(--border-subtle)] font-mono text-[10px] text-[var(--text-secondary)] shadow-2xs">↑</kbd>
            <kbd class="px-1.5 py-0.5 rounded bg-[var(--surface-elevated)] border border-[var(--border-subtle)] font-mono text-[10px] text-[var(--text-secondary)] shadow-2xs">↓</kbd>
            <span>切帧</span>
            <kbd class="px-1.5 py-0.5 rounded bg-[var(--surface-elevated)] border border-[var(--border-subtle)] font-mono text-[10px] text-[var(--text-secondary)] shadow-2xs">Enter</kbd>
            <span>详情</span>
          </span>
        </template>
        <template #actions>
          <UiTooltip content="刷新远端轨迹">
            <UiButton
              variant="outline"
              size="sm"
              :disabled="loading"
              class="refresh-btn"
              @click="fetchFrames"
            >
              <Icons name="refresh" size="14" :class="loading ? 'animate-spin' : ''" />
              {{ loading ? '拉取中...' : '刷新轨迹' }}
            </UiButton>
          </UiTooltip>
        </template>
      </UiPageHeader>

      <!-- Filter Bar: 毛玻璃过滤条 -->
      <div class="swiss-card p-3.5 sm:p-4 mb-4 flex flex-wrap items-center gap-3 sm:gap-4 text-sm shrink-0">
        <div class="flex items-center gap-2">
          <span class="text-[var(--text-secondary)] font-medium text-xs sm:text-sm whitespace-nowrap">端点:</span>
          <input
            v-model="filterEndpoint"
            type="text"
            placeholder="搜索 /v1/..."
            class="input-search text-xs sm:text-sm bg-[var(--surface-elevated)] hover:bg-[var(--surface-elevated)] focus:bg-[var(--surface-elevated)] border border-[var(--border-control)] rounded-lg px-3 py-1.5 text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:outline-none focus:ring-3 focus:ring-brand-500/15 focus:border-brand-500 transition-[color,background-color,border-color,box-shadow,transform,opacity] duration-150 w-36 sm:w-48"
          />
        </div>

        <div class="flex items-center gap-2">
          <span class="text-[var(--text-secondary)] font-medium text-xs sm:text-sm whitespace-nowrap">状态:</span>
          <select
            v-model="filterStatus"
            class="select-box text-xs sm:text-sm bg-[var(--surface-elevated)] hover:bg-[var(--surface-elevated)] focus:bg-[var(--surface-elevated)] border border-[var(--border-control)] rounded-lg px-2.5 py-1.5 text-[var(--text-primary)] focus:outline-none focus:ring-3 focus:ring-brand-500/15 focus:border-brand-500 transition-[color,background-color,border-color,box-shadow,transform,opacity] duration-150 cursor-pointer"
          >
            <option value="all">全部状态</option>
            <option value="2xx">2xx 成功</option>
            <option value="4xx">4xx 客户端异常</option>
            <option value="5xx">5xx 服务端错误</option>
            <option value="error">全部异常</option>
          </select>
        </div>

        <div class="flex items-center gap-2">
          <span class="text-[var(--text-secondary)] font-medium text-xs sm:text-sm whitespace-nowrap">Provider:</span>
          <select
            v-model="filterProvider"
            class="select-box text-xs sm:text-sm bg-[var(--surface-elevated)] hover:bg-[var(--surface-elevated)] focus:bg-[var(--surface-elevated)] border border-[var(--border-control)] rounded-lg px-2.5 py-1.5 text-[var(--text-primary)] focus:outline-none focus:ring-3 focus:ring-brand-500/15 focus:border-brand-500 transition-[color,background-color,border-color,box-shadow,transform,opacity] duration-150 cursor-pointer"
          >
            <option value="all">全部 Provider</option>
            <option v-for="prov in availableProviders" :key="prov" :value="prov">
              {{ prov }}
            </option>
          </select>
        </div>

        <div class="ml-auto text-[var(--text-muted)] font-mono tabular-nums text-xs sm:text-sm font-medium">
          共 {{ filteredFrames.length }} / {{ frames.length }} 帧
        </div>
      </div>

      <!-- 首屏骨架：首次拉取未完成且无帧时展示，轮询不闪烁；空列表仍走下方空态 -->
      <RecorderSkeleton v-if="!hasLoadedOnce && frames.length === 0" />

      <!-- 主列表容器：毛玻璃卡片包裹，撑满视口剩余高度，可纵横滚动无右侧滚动条 -->
      <div v-else class="swiss-card flex-1 min-h-0 flex flex-col overflow-hidden">
        <!-- 宽表格容器：支持横向宽展铺开与无滚动条纵向滚动 -->
        <div
          ref="tableContainerRef"
          class="flex-1 min-h-0 overflow-auto no-scrollbar scrollbar-none"
        >
          <table class="w-full min-w-[1240px] border-collapse text-left text-sm">
            <!-- 固顶表头 -->
            <thead class="sticky top-0 z-10 bg-[var(--surface-table-header)] backdrop-blur-md border-b border-[var(--border-subtle)] text-xs font-semibold text-[var(--text-secondary)] select-none shadow-2xs">
              <tr>
                <th class="py-3.5 pl-8 pr-4 w-28">状态</th>
                <th class="py-3.5 px-4 w-28">耗时</th>
                <th class="py-3.5 px-4 min-w-[220px]">端点</th>
                <th class="py-3.5 px-4 w-32">Provider</th>
                <th class="py-3.5 px-4 w-36">模型</th>
                <th class="py-3.5 px-4 w-36">Key 标识</th>
                <th class="py-3.5 px-4 min-w-[200px]">摘要 / Payload</th>
                <th class="py-3.5 pl-4 pr-8 w-48 text-right">时间</th>
              </tr>
            </thead>

            <tbody class="divide-y divide-[var(--border-row)]">
              <tr
                v-for="(frame, idx) in paginatedFrames"
                :key="frameKey(frame)"
                :ref="(el) => { if (el) listRowsRef[idx] = el as HTMLTableRowElement; }"
                class="table-row cursor-pointer transition-colors duration-100 select-none group border-l-2 border-l-transparent focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--accent-primary)] focus-visible:ring-inset"
                :class="{
                  'bg-[var(--status-purple-bg)] font-medium border-l-[var(--accent-primary)]!': selectedIndex === idx,
                  'hover:bg-[var(--surface-hover)]': selectedIndex !== idx,
                  'bg-[var(--status-danger-bg)]': isErrorFrame(frame) && selectedIndex !== idx,
                }"
                @click="openFrame(frame, idx)"
              >
                <!-- 状态 -->
                <td class="py-3.5 pl-8 pr-4 whitespace-nowrap">
                  <div class="inline-flex items-center gap-1.5">
                    <span
                      class="badge inline-flex items-center px-2 py-0.5 rounded font-mono text-xs font-semibold"
                      :class="isErrorFrame(frame) ? 'status-err' : 'status-ok'"
                    >
                      {{ frame.status_code ?? 'ERR' }}
                    </span>
                    <span
                      v-if="frame.attempt !== undefined && frame.attempt !== null"
                      class="px-1.5 py-0.5 rounded bg-[var(--status-warning-bg)] text-[var(--status-warning-fg)] border border-[var(--status-warning-border)] font-mono text-[10px] font-semibold"
                    >
                      #{{ frame.attempt }}
                    </span>
                  </div>
                </td>

                <!-- 耗时 -->
                <td class="py-3.5 px-4 whitespace-nowrap font-mono tabular-nums text-xs text-[var(--text-secondary)]">
                  {{ frame.latency_ms }} ms
                </td>

                <!-- 端点 -->
                <td class="py-3.5 px-4 font-mono text-xs text-[var(--text-primary)]">
                  <div class="truncate max-w-[320px]" :title="frame.endpoint">
                    {{ frame.endpoint }}
                  </div>
                </td>

                <!-- Provider -->
                <td class="py-3.5 px-4 whitespace-nowrap text-xs text-[var(--text-secondary)]">
                  <span class="inline-flex items-center px-2 py-0.5 rounded bg-[var(--surface-inset)] border border-[var(--border-subtle)] text-[var(--text-secondary)] font-medium">
                    {{ frame.provider || '--' }}
                  </span>
                </td>

                <!-- 模型 -->
                <td class="py-3.5 px-4 text-xs text-[var(--text-secondary)]">
                  <div class="truncate max-w-[160px] font-mono" :title="frame.model || '--'">
                    {{ frame.model || '--' }}
                  </div>
                </td>

                <!-- Key 标识 (无需脱敏) -->
                <td class="py-3.5 px-4 whitespace-nowrap font-mono text-xs text-[var(--text-primary)] font-medium">
                  <span :title="frame.key_id">
                    {{ frame.key_id || '--' }}
                  </span>
                </td>

                <!-- 摘要 / 响应概览 -->
                <td class="py-3.5 px-4 text-xs font-mono text-[var(--text-muted)]">
                  <div class="truncate max-w-[280px]" :title="frame.error || frame.request_snippet || frame.response_snippet || '--'">
                    <span v-if="frame.error" class="text-[var(--status-danger-fg)] font-semibold">
                      [Err] {{ frame.error }}
                    </span>
                    <span v-else-if="frame.stream_flow?.chunks" class="text-[var(--status-success-fg)]">
                      [Stream] {{ frame.stream_flow.chunks }} chunks / {{ formatMsInt(frame.stream_flow.ttft_ms) }}ms ttft
                    </span>
                    <span v-else>
                      {{ frame.request_snippet || frame.response_snippet || '--' }}
                    </span>
                  </div>
                </td>

                <!-- 时间 -->
                <td class="py-3.5 pl-4 pr-8 whitespace-nowrap text-right font-mono tabular-nums text-xs text-[var(--text-muted)]">
                  {{ formatDateTime(frame.timestamp) }}
                </td>
              </tr>
            </tbody>
          </table>

          <!-- 空态 -->
          <UiEmptyState
            v-if="filteredFrames.length === 0"
            icon="info"
            title="暂无匹配的轨迹帧"
            description="当前筛选条件下没有记录，可调整过滤条件或刷新重试。"
          />
        </div>

        <!-- 底部毛玻璃分页组件 -->
        <div class="shrink-0 flex flex-wrap items-center justify-between gap-3 px-8 py-3 bg-[var(--surface-l2)] backdrop-blur-xs border-t border-[var(--border-subtle)] text-xs text-[var(--text-secondary)] select-none">
          <div class="flex items-center gap-2">
            <span>每页显示:</span>
            <select
              v-model="pageSize"
              class="bg-[var(--surface-elevated)] border border-[var(--border-control)] rounded px-2 py-1 text-xs text-[var(--text-primary)] focus:outline-none focus:ring-3 focus:ring-brand-500/15 focus:border-brand-500 cursor-pointer"
            >
              <option v-for="opt in pageSizeOptions" :key="opt" :value="opt">
                {{ opt }} 条
              </option>
            </select>
            <span class="text-[var(--text-muted)] tabular-nums ml-2">
              显示第 {{ filteredFrames.length > 0 ? (currentPage - 1) * pageSize + 1 : 0 }} - {{ Math.min(currentPage * pageSize, filteredFrames.length) }} 条
            </span>
          </div>

          <div class="flex items-center gap-1.5 ml-auto">
            <UiButton
              variant="outline"
              size="sm"
              :disabled="currentPage <= 1"
              class="h-7 px-2.5 text-xs"
              @click="changePage(currentPage - 1)"
            >
              <Icons name="chevron-left" size="14" />
              上一页
            </UiButton>

            <span class="px-2 font-mono tabular-nums text-xs text-[var(--text-secondary)]">
              {{ currentPage }} / {{ totalPages }}
            </span>

            <UiButton
              variant="outline"
              size="sm"
              :disabled="currentPage >= totalPages"
              class="h-7 px-2.5 text-xs"
              @click="changePage(currentPage + 1)"
            >
              下一页
              <Icons name="chevron-right" size="14" />
            </UiButton>
          </div>
        </div>
      </div>
    </main>

    <!-- Frame Details Drawer -->
    <FrameDrawer
      :frame="activeFrame"
      :is-open="isDrawerOpen"
      :notice="fullDisabledNotice"
      @close="closeDrawer"
      @dismiss-notice="fullDisabledNotice = null"
    />
  </div>
</template>

<style scoped>
.badge {
  letter-spacing: 0.02em;
}

.status-ok {
  background: var(--status-ok-bg);
  color: var(--status-ok-fg);
  border: 1px solid var(--status-ok-border);
}

.status-err {
  background: var(--status-err-bg);
  color: var(--status-err-fg);
  border: 1px solid var(--status-err-border);
}
</style>
