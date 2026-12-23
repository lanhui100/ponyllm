<script setup lang="ts">
defineProps<{
  modelValue: 'all' | 'inactive' | 'expiring';
  totalCount: number;
  inactiveCount: number;
  expiringOrExpiredCount: number;
}>();

const emit = defineEmits<{
  (e: 'update:modelValue', value: 'all' | 'inactive' | 'expiring'): void;
}>();
</script>

<template>
  <div
    v-if="inactiveCount > 0 || expiringOrExpiredCount > 0"
    class="flex flex-wrap items-center gap-1.5 px-2 pb-1.5 text-xs"
    data-testid="model-lifecycle-filters"
  >
    <button
      type="button"
      data-testid="filter-models-all"
      class="px-2 py-0.5 rounded-md border transition-colors cursor-pointer"
      :class="modelValue === 'all' ? 'bg-[var(--action-primary-bg)] text-[var(--action-primary-fg)] border-[var(--action-primary-bg)]' : 'bg-[var(--surface-inset)] text-[var(--text-secondary)] border-[var(--border-subtle)] hover:border-[var(--border-strong)]'"
      @click="emit('update:modelValue', 'all')"
    >
      全部 ({{ totalCount }})
    </button>
    <button
      v-if="inactiveCount > 0"
      type="button"
      data-testid="filter-models-inactive"
      class="px-2 py-0.5 rounded-md border transition-colors cursor-pointer"
      :class="modelValue === 'inactive' ? 'bg-[var(--status-danger-dot)] text-white border-[var(--status-danger-dot)]' : 'bg-[var(--status-danger-bg)] text-[var(--status-danger-fg)] border-[var(--status-danger-border)] hover:border-[var(--status-danger-border)]'"
      @click="emit('update:modelValue', 'inactive')"
    >
      仅失活 ({{ inactiveCount }})
    </button>
    <button
      v-if="expiringOrExpiredCount > 0"
      type="button"
      data-testid="filter-models-expiring"
      class="px-2 py-0.5 rounded-md border transition-colors cursor-pointer"
      :class="modelValue === 'expiring' ? 'bg-[var(--status-warning-dot)] text-white border-[var(--status-warning-dot)]' : 'bg-[var(--status-warning-bg)] text-[var(--status-warning-fg)] border-[var(--status-warning-border)] hover:border-[var(--status-warning-border)]'"
      @click="emit('update:modelValue', 'expiring')"
    >
      限时/已过期 ({{ expiringOrExpiredCount }})
    </button>
  </div>
</template>
