<script setup lang="ts">
import { computed } from 'vue';

const props = withDefaults(
  defineProps<{
    variant?: 'default' | 'outline' | 'ghost' | 'destructive' | 'secondary';
    size?: 'default' | 'sm' | 'lg' | 'icon';
    disabled?: boolean;
    type?: 'button' | 'submit' | 'reset';
    class?: string;
  }>(),
  {
    variant: 'default',
    size: 'default',
    disabled: false,
    type: 'button',
    class: '',
  }
);

const emit = defineEmits<{
  (e: 'click', event: MouseEvent): void;
}>();

const variantClasses = computed(() => {
  switch (props.variant) {
    case 'outline':
      return 'bg-[var(--surface-l2)] text-[var(--text-primary)] hover:bg-[var(--surface-elevated)] border border-[var(--border-subtle)] shadow-2xs';
    case 'ghost':
      return 'bg-transparent text-[var(--text-secondary)] hover:text-[var(--text-primary)] hover:bg-[var(--surface-hover)]';
    case 'destructive':
      return 'bg-[var(--action-danger-bg)] text-white hover:bg-[var(--action-danger-hover)] shadow-2xs border-0';
    case 'secondary':
      return 'bg-[var(--surface-inset)] text-[var(--text-primary)] hover:bg-[var(--surface-hover)] border border-[var(--border-subtle)]';
    case 'default':
    default:
      return 'bg-[var(--action-primary-bg)] text-[var(--action-primary-fg)] hover:opacity-90 shadow-2xs';
  }
});

const sizeClasses = computed(() => {
  switch (props.size) {
    case 'sm':
      return 'h-8.5 px-3 text-[13px] font-medium rounded-xl gap-1.5';
    case 'lg':
      return 'h-11 px-5 text-base font-medium rounded-xl gap-2.5';
    case 'icon':
      return 'h-8.5 w-8.5 p-0 justify-center rounded-xl';
    case 'default':
    default:
      return 'h-9.5 px-4 text-sm font-medium rounded-xl gap-2';
  }
});
</script>

<template>
  <button
    :type="type"
    :disabled="disabled"
    class="inline-flex items-center justify-center font-medium transition-[color,background-color,border-color,box-shadow,transform,opacity] duration-150 cursor-pointer disabled:opacity-40 disabled:cursor-not-allowed select-none enabled:active:scale-[0.98] focus:outline-none focus-visible:ring-2 focus-visible:ring-brand-500/45 focus-visible:ring-offset-1"
    :class="[variantClasses, sizeClasses, props.class]"
    @click="emit('click', $event)"
  >
    <slot />
  </button>
</template>
