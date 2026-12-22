<script setup lang="ts">
import { computed } from 'vue';

defineOptions({ inheritAttrs: false });

const props = withDefaults(
  defineProps<{
    modelValue?: string | number | null;
    size?: 'sm' | 'default' | 'lg';
    error?: boolean;
    mono?: boolean;
    modelModifiers?: Record<string, boolean>;
    class?: string;
  }>(),
  {
    modelValue: '',
    size: 'default',
    error: false,
    mono: false,
    modelModifiers: () => ({}),
    class: '',
  }
);

const emit = defineEmits<{
  (e: 'update:modelValue', value: string | number): void;
}>();

const sizeClass = computed(() => {
  switch (props.size) {
    case 'sm':
      return 'h-8 px-2.5 text-xs';
    case 'lg':
      return 'h-10.5 px-3.5 text-sm';
    case 'default':
    default:
      return 'h-9 px-3 text-sm';
  }
});

function onInput(event: Event) {
  const target = event.target as HTMLInputElement;
  const val = target.type === 'number' && target.value !== '' ? Number(target.value) : target.value;
  emit('update:modelValue', val);
}
</script>

<template>
  <input
    v-bind="$attrs"
    :value="modelValue ?? ''"
    class="w-full rounded-xl bg-[var(--surface-l2)] read-only:bg-[var(--surface-inset)] text-[var(--text-primary)] placeholder:text-[var(--text-muted)] border transition-[color,background-color,border-color,box-shadow] duration-150 focus:outline-none focus:bg-[var(--surface-elevated)] disabled:opacity-50 disabled:cursor-not-allowed"
    :class="[
      sizeClass,
      mono ? 'font-mono' : '',
      error
        ? 'border-[var(--status-danger-border)] focus:border-[var(--status-danger-dot)] focus:ring-3 focus:ring-[var(--status-danger-bg)]'
        : 'border-[var(--border-subtle)] hover:border-[var(--border-strong)] focus:border-[var(--accent-primary)] focus:ring-3 focus:ring-[var(--brand-50)]',
      props.class,
    ]"
    @input="onInput"
  />
</template>
