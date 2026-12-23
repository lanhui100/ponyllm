<script setup lang="ts">
import Icons from '../ui/Icons.vue';
import UiTooltip from '../ui/UiTooltip.vue';
import { TTL_PRESETS, computeTtlExpiresAt } from './modelLifecycleHelpers';

const props = defineProps<{
  expiresAt: string;
  lifecycleNote: string;
}>();

const emit = defineEmits<{
  (e: 'update:expiresAt', value: string): void;
  (e: 'update:lifecycleNote', value: string): void;
}>();

function applyPreset(days: number) {
  emit('update:expiresAt', computeTtlExpiresAt(days));
}
</script>

<template>
  <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-start pt-1">
    <div class="sm:col-span-3 text-[var(--text-secondary)] font-medium text-xs pt-1.5">
      <span class="flex items-center gap-1">
        <span>有效期</span>
        <UiTooltip content="可选 RFC 3339 UTC 过期时间（如 2027-01-31T00:00:00Z）。到期后自动从路由与 /v1/models 下线，留空表示永久有效。">
          <Icons name="info" size="12" class="text-[var(--text-muted)] cursor-pointer" />
        </UiTooltip>
      </span>
    </div>
    <div class="sm:col-span-9 space-y-2">
      <div class="flex flex-wrap items-center gap-1.5">
        <button
          v-for="preset in TTL_PRESETS"
          :key="preset.testid"
          type="button"
          :data-testid="preset.testid"
          class="px-2 py-0.5 rounded-md text-xs font-medium border transition-colors cursor-pointer"
          :class="[
            preset.days === 0 && !props.expiresAt.trim()
              ? 'bg-[var(--action-primary-bg)] text-[var(--action-primary-fg)] border-[var(--action-primary-bg)]'
              : 'bg-[var(--surface-elevated)] text-[var(--text-secondary)] border-[var(--border-subtle)] hover:border-[var(--border-strong)]'
          ]"
          @click="applyPreset(preset.days)"
        >
          {{ preset.label }}
        </button>
      </div>
      <input
        :value="props.expiresAt"
        type="text"
        placeholder="留空 = 永久有效；或填 RFC 3339 UTC 如 2027-01-31T00:00:00Z"
        class="w-full bg-[var(--surface-elevated)] border border-[var(--border-subtle)] rounded-lg px-2.5 py-1.5 text-xs text-[var(--text-primary)] font-mono focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
        data-testid="model-expires-at-input"
        @input="emit('update:expiresAt', ($event.target as HTMLInputElement).value)"
      />
      <input
        :value="props.lifecycleNote"
        type="text"
        maxlength="512"
        placeholder="生命周期备注（选填，如：限免活动截止 1 月底）"
        class="w-full bg-[var(--surface-elevated)] border border-[var(--border-subtle)] rounded-lg px-2.5 py-1.5 text-xs text-[var(--text-primary)] focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
        data-testid="model-lifecycle-note-input"
        @input="emit('update:lifecycleNote', ($event.target as HTMLInputElement).value)"
      />
    </div>
  </div>
</template>
