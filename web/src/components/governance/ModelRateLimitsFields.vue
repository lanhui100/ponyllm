<script setup lang="ts">
import Icons from '../ui/Icons.vue';
import UiTooltip from '../ui/UiTooltip.vue';
import type { EditableRateLimits } from './modelFormHelpers';

const props = defineProps<{
  rateLimits: EditableRateLimits;
}>();

const emit = defineEmits<{
  (e: 'clear'): void;
}>();
</script>

<template>
  <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-start pt-1">
    <div class="sm:col-span-3 text-[var(--text-secondary)] font-medium text-xs pt-1.5">
      <span class="flex items-center gap-1">
        <span>频率限额</span>
        <UiTooltip content="每 key 短窗限额（RPM/TPM/窗口秒数/并发）。留空 = 未配置（继承服务商默认）。cached token 是否计入 TPM 可按上游口径勾选。">
          <Icons name="info" size="12" class="text-[var(--text-muted)] cursor-pointer" />
        </UiTooltip>
      </span>
      <p class="text-3xs text-[var(--text-muted)] font-normal mt-0.5">RPM/TPM/窗口/并发</p>
    </div>
    <div class="sm:col-span-9 grid grid-cols-2 gap-2.5" data-testid="model-rate-limits">
      <div>
        <label class="block text-[var(--text-muted)] mb-0.5 text-3xs">RPM（每分钟请求数）</label>
        <input
          v-model="props.rateLimits.rpm"
          type="text"
          inputmode="numeric"
          placeholder="如 10"
          class="w-full bg-[var(--surface-elevated)] border border-[var(--border-subtle)] rounded px-2.5 py-1 text-xs text-[var(--text-primary)] font-mono focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
          data-testid="model-rpm-input"
        />
      </div>
      <div>
        <label class="block text-[var(--text-muted)] mb-0.5 text-3xs">TPM（每分钟 token 数）</label>
        <input
          v-model="props.rateLimits.tpm"
          type="text"
          inputmode="numeric"
          placeholder="如 100000"
          class="w-full bg-[var(--surface-elevated)] border border-[var(--border-subtle)] rounded px-2.5 py-1 text-xs text-[var(--text-primary)] font-mono focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
          data-testid="model-tpm-input"
        />
      </div>
      <div>
        <label class="block text-[var(--text-muted)] mb-0.5 text-3xs">窗口秒数</label>
        <input
          v-model="props.rateLimits.window_secs"
          type="text"
          inputmode="numeric"
          placeholder="默认 60"
          class="w-full bg-[var(--surface-elevated)] border border-[var(--border-subtle)] rounded px-2.5 py-1 text-xs text-[var(--text-primary)] font-mono focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
          data-testid="model-window-secs-input"
        />
      </div>
      <div>
        <label class="block text-[var(--text-muted)] mb-0.5 text-3xs">并发上限</label>
        <input
          v-model="props.rateLimits.concurrency"
          type="text"
          inputmode="numeric"
          placeholder="如 4"
          class="w-full bg-[var(--surface-elevated)] border border-[var(--border-subtle)] rounded px-2.5 py-1 text-xs text-[var(--text-primary)] font-mono focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
          data-testid="model-concurrency-input"
        />
      </div>
      <label class="col-span-2 inline-flex items-center gap-1.5 text-xs text-[var(--text-secondary)] select-none cursor-pointer pt-0.5">
        <input
          v-model="props.rateLimits.count_cached"
          type="checkbox"
          class="rounded border-[var(--border-control)] text-[var(--text-primary)] focus:ring-0 cursor-pointer"
          data-testid="model-count-cached-input"
        />
        <span>缓存 token 计入 TPM</span>
      </label>
      <div class="col-span-2 flex items-center gap-2 pt-0.5">
        <button
          type="button"
          class="text-3xs text-[var(--text-muted)] hover:text-[var(--status-danger-fg)] underline underline-offset-2 cursor-pointer transition-colors"
          data-testid="model-rate-limits-clear"
          @click.prevent="emit('clear')"
        >
          清除限额（置回未配置）
        </button>
      </div>
    </div>
  </div>
</template>
