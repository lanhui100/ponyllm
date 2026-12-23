<script setup lang="ts">
import { computed } from 'vue';

const props = withDefaults(
  defineProps<{
    variant?: 'default' | 'secondary' | 'success' | 'warning' | 'destructive' | 'outline' | 'teal';
    dot?: boolean;
    class?: string;
  }>(),
  {
    variant: 'default',
    dot: false,
    class: '',
  }
);

const variantClass = computed(() => {
  switch (props.variant) {
    case 'secondary':
      return 'bg-[var(--surface-inset)] text-[var(--text-secondary)] border border-[var(--border-subtle)]';
    case 'success':
      return 'bg-[var(--status-success-bg)] text-[var(--status-success-fg)] border border-[var(--status-success-border)]';
    case 'warning':
      return 'bg-[var(--status-warning-bg)] text-[var(--status-warning-fg)] border border-[var(--status-warning-border)]';
    case 'destructive':
      return 'bg-[var(--status-danger-bg)] text-[var(--status-danger-fg)] border border-[var(--status-danger-border)]';
    case 'teal':
      return 'bg-[var(--status-sky-bg)] text-[var(--status-sky-fg)] border border-[var(--status-sky-border)]';
    case 'outline':
      return 'bg-[var(--surface-l2)] text-[var(--text-secondary)] border border-[var(--border-subtle)]';
    case 'default':
    default:
      return 'bg-[var(--surface-inset)] text-[var(--text-primary)] border border-[var(--border-subtle)]';
  }
});

const dotClass = computed(() => {
  switch (props.variant) {
    case 'success':
      return 'bg-[var(--status-success-dot)]';
    case 'warning':
      return 'bg-[var(--status-warning-dot)]';
    case 'destructive':
      return 'bg-[var(--status-danger-dot)]';
    case 'teal':
      return 'bg-[var(--status-success-dot)]';
    default:
      return 'bg-[var(--text-muted)]';
  }
});
</script>

<template>
  <span
    class="inline-flex items-center gap-1.5 px-2.5 py-0.5 rounded-full text-xs font-medium leading-snug tracking-normal"
    :class="[variantClass, props.class]"
  >
    <span v-if="dot" class="w-1.5 h-1.5 rounded-full shrink-0" :class="dotClass" aria-hidden="true" />
    <slot />
  </span>
</template>
