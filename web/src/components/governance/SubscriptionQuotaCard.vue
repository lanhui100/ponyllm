<script setup lang="ts">
import { ref, computed } from 'vue';
import Icons from '../ui/Icons.vue';
import UiButton from '../ui/UiButton.vue';
import UiCollapsible from '../ui/UiCollapsible.vue';
import { formatTokenHuman } from '../../utils/format';

export interface SubscriptionQuotaWindow {
  /** Machine key for the window, e.g. `5h`, `daily`, `weekly`, `monthly`. */
  id: string;
  /** Human-readable short label, e.g. `5 小时`, `周配额`. */
  label: string;
  /** Remaining percentage in [0, 100], or `null` when not yet probed / unsupported. */
  remainingPercent: number | null;
  /** Optional countdown or status hint, e.g. `3小时20分后重置`. */
  resetHint?: string;
  /** Optional observed token usage in this window. */
  usedTokens?: number;
  /** Optional estimated token capacity for this window. */
  capacityTokens?: number;
}

export interface SubscriptionAccountRow {
  id: string;
  label?: string;
  state: 'active' | 'cooling_down' | 'disabled' | string;
  /** Per-window remaining percentage keyed by window `id`. */
  windowPercents?: Record<string, number | null>;
  resetHint?: string;
  tierLabel?: string;
}

const props = withDefaults(
  defineProps<{
    providerName: string;
    subtitle?: string;
    windows: SubscriptionQuotaWindow[];
    totalAccounts: number;
    activeAccounts: number;
    coolingAccounts?: number;
    disabledAccounts?: number;
    accounts?: SubscriptionAccountRow[];
    isRefreshing?: boolean;
    adminWriteEnabled?: boolean;
  }>(),
  {
    subtitle: '',
    coolingAccounts: 0,
    disabledAccounts: 0,
    accounts: () => [],
    isRefreshing: false,
    adminWriteEnabled: true,
  }
);

const emit = defineEmits<{
  (e: 'refresh'): void;
}>();

const showAccounts = ref(false);

function normalizePercent(v: number | null | undefined): number | null {
  if (typeof v !== 'number' || !Number.isFinite(v)) {
    return null;
  }
  return Math.max(0, Math.min(100, Math.round(v)));
}

function isPositiveFinite(v: number | null | undefined): v is number {
  return typeof v === 'number' && Number.isFinite(v) && v > 0;
}

const clampedWindows = computed(() =>
  props.windows.map((w) => ({
    ...w,
    percent: normalizePercent(w.remainingPercent),
    usedTokensSafe: isPositiveFinite(w.usedTokens) ? w.usedTokens : null,
    capacityTokensSafe: isPositiveFinite(w.capacityTokens) ? w.capacityTokens : null,
  }))
);

const healthTone = computed<'healthy' | 'degraded' | 'empty'>(() => {
  if (props.totalAccounts === 0) return 'empty';
  if (props.activeAccounts === 0) return 'degraded';
  if (props.disabledAccounts > 0 || props.coolingAccounts > 0) return 'degraded';
  return 'healthy';
});

function barFillClass(percent: number | null): string {
  if (percent == null) return 'bg-slate-200';
  if (percent >= 60) return 'bg-emerald-500';
  if (percent >= 25) return 'bg-amber-500';
  return 'bg-rose-500';
}

function percentTextClass(percent: number | null): string {
  if (percent == null) return 'text-slate-400';
  if (percent >= 60) return 'text-emerald-700';
  if (percent >= 25) return 'text-amber-700';
  return 'text-rose-600';
}

function accountStateBadge(state: string): { label: string; cls: string } {
  if (state === 'active') {
    return { label: '可用', cls: 'bg-emerald-50 text-emerald-700' };
  }
  if (state === 'cooling_down') {
    return { label: '冷却中', cls: 'bg-amber-50 text-amber-700' };
  }
  return { label: '已禁用', cls: 'bg-rose-50 text-rose-700' };
}
</script>

<template>
  <section
    class="swiss-card p-5 space-y-4"
    data-testid="subscription-quota-card"
  >
    <!-- L1 Glance Header -->
    <div class="flex items-center justify-between gap-3">
      <div class="flex items-center gap-3 min-w-0">
        <div class="w-9 h-9 rounded-xl bg-orange-50 text-orange-600 flex items-center justify-center shrink-0">
          <Icons name="zap" size="18" />
        </div>
        <div class="min-w-0">
          <div class="flex items-center gap-2">
            <h3 class="text-[15px] font-semibold text-slate-900 tracking-tight truncate">
              {{ providerName }}
            </h3>
            <span
              class="inline-flex items-center gap-1.5 px-2 py-0.5 rounded-full text-[12px] font-medium select-none"
              :class="
                healthTone === 'healthy'
                  ? 'bg-emerald-50 text-emerald-700'
                  : healthTone === 'degraded'
                    ? 'bg-amber-50 text-amber-700'
                    : 'bg-slate-100 text-slate-500'
              "
              data-testid="subscription-availability-pill"
            >
              <span
                class="w-1.5 h-1.5 rounded-full"
                :class="
                  healthTone === 'healthy'
                    ? 'bg-emerald-500'
                    : healthTone === 'degraded'
                      ? 'bg-amber-500'
                      : 'bg-slate-400'
                "
              />
              {{ activeAccounts }}/{{ totalAccounts }} 可用
            </span>
          </div>
          <p v-if="subtitle" class="text-xs text-slate-500 mt-0.5 truncate">
            {{ subtitle }}
          </p>
        </div>
      </div>

      <UiButton
        variant="ghost"
        size="sm"
        :disabled="isRefreshing || !adminWriteEnabled"
        class="text-slate-600 hover:text-slate-900 text-xs h-8 px-2.5 shrink-0"
        data-testid="subscription-refresh-btn"
        @click="emit('refresh')"
      >
        <Icons name="refresh" size="13" :class="isRefreshing ? 'animate-spin' : ''" />
        {{ isRefreshing ? '刷新中' : '刷新配额' }}
      </UiButton>
    </div>

    <!-- L1 Multi-Window Progress Bars -->
    <div
      v-if="clampedWindows.length > 0"
      class="grid grid-cols-1 sm:grid-cols-2 gap-3.5"
      data-testid="subscription-windows-grid"
    >
      <div
        v-for="win in clampedWindows"
        :key="win.id"
        class="rounded-xl bg-white/55 border border-white/60 px-3.5 py-2.5 space-y-1.5"
        :data-testid="`subscription-window-${win.id}`"
      >
        <div class="flex items-baseline justify-between gap-2">
          <span class="text-xs font-medium text-slate-600">{{ win.label }}</span>
          <span
            class="font-mono text-sm font-semibold tabular-nums"
            :class="percentTextClass(win.percent)"
          >
            {{ win.percent == null ? '--' : `${win.percent}%` }}
          </span>
        </div>

        <div
          class="h-1.5 w-full rounded-full bg-slate-100 overflow-hidden"
          role="progressbar"
          aria-valuemin="0"
          aria-valuemax="100"
          :aria-valuenow="win.percent ?? undefined"
          :aria-label="`${providerName} ${win.label} 剩余配额`"
        >
          <div
            class="h-full rounded-full transition-[color,background-color,border-color,box-shadow,transform,opacity] duration-300"
            :class="barFillClass(win.percent)"
            :style="{ width: `${win.percent ?? 0}%` }"
          />
        </div>

        <div class="flex items-center justify-between text-[11px] text-slate-500 pt-0.5">
          <span class="truncate">{{ win.resetHint || (win.percent == null ? '等待刷新' : '配额正常') }}</span>
          <span
            v-if="win.usedTokensSafe != null"
            class="font-mono tabular-nums shrink-0 ml-2"
          >
            {{ formatTokenHuman(win.usedTokensSafe) }}<template v-if="win.capacityTokensSafe != null"> / {{ formatTokenHuman(win.capacityTokensSafe) }}</template>
          </span>
        </div>
      </div>
    </div>

    <!-- L2 Progressive Disclosure: Per-Account Breakdown (folded by default) -->
    <div v-if="accounts.length > 0" class="pt-1 border-t border-slate-100/80">
      <button
        type="button"
        class="inline-flex items-center gap-1.5 text-xs font-medium text-slate-600 hover:text-slate-900 cursor-pointer select-none py-0.5"
        :aria-expanded="showAccounts"
        data-testid="subscription-accounts-toggle"
        @click="showAccounts = !showAccounts"
      >
        <Icons :name="showAccounts ? 'chevron-down' : 'chevron-right'" size="13" />
        <span>{{ showAccounts ? '收起账号明细' : `查看 ${accounts.length} 个账号明细` }}</span>
        <span
          v-if="coolingAccounts > 0 || disabledAccounts > 0"
          class="inline-flex items-center gap-1 ml-1 text-[11px] text-amber-700"
        >
          <span class="w-1.5 h-1.5 rounded-full bg-orange-500" />
          <template v-if="coolingAccounts > 0">{{ coolingAccounts }} 冷却</template>
          <template v-if="coolingAccounts > 0 && disabledAccounts > 0"> · </template>
          <template v-if="disabledAccounts > 0">{{ disabledAccounts }} 禁用</template>
        </span>
      </button>

      <UiCollapsible :open="showAccounts">
        <div class="mt-2.5 space-y-1.5" data-testid="subscription-accounts-list">
          <div
            v-for="acc in accounts"
            :key="acc.id"
            class="flex items-center justify-between gap-3 px-3 py-2 rounded-lg bg-white/50 border border-slate-100 text-xs"
            :data-testid="`subscription-account-${acc.id}`"
          >
            <div class="flex items-center gap-2 min-w-0">
              <span class="font-mono text-slate-800 truncate">{{ acc.label || acc.id }}</span>
              <span
                v-if="acc.tierLabel"
                class="px-1.5 py-0.5 rounded bg-slate-100 text-slate-600 text-[11px] font-medium shrink-0"
              >
                {{ acc.tierLabel }}
              </span>
            </div>

            <div class="flex items-center gap-2.5 shrink-0">
              <template v-for="win in clampedWindows" :key="win.id">
                <span
                  v-if="acc.windowPercents && win.id in acc.windowPercents"
                  class="font-mono tabular-nums text-[11px]"
                  :class="percentTextClass(normalizePercent(acc.windowPercents[win.id]))"
                >
                  {{ win.label }} {{ normalizePercent(acc.windowPercents[win.id]) == null ? '--' : `${normalizePercent(acc.windowPercents[win.id])}%` }}
                </span>
              </template>
              <span v-if="acc.resetHint" class="text-[11px] text-slate-400 hidden sm:inline">
                {{ acc.resetHint }}
              </span>
              <span
                class="px-1.5 py-0.5 rounded text-[11px] font-medium"
                :class="accountStateBadge(acc.state).cls"
              >
                {{ accountStateBadge(acc.state).label }}
              </span>
            </div>
          </div>
        </div>
      </UiCollapsible>
    </div>
  </section>
</template>
