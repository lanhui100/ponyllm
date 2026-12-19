<script setup lang="ts">
import { computed } from 'vue';

defineOptions({ inheritAttrs: false });

const props = withDefaults(
  defineProps<{
    modelValue?: string | number | null;
    size?: 'sm' | 'default' | 'lg';
    error?: boolean;
    mono?: boolean;
    class?: string;
  }>(),
  {
    modelValue: '',
    size: 'default',
    error: false,
    mono: false,
    class: '',
  }
);

const emit = defineEmits<{
  (e: 'update:modelValue', value: string): void;
}>();

const sizeClass = computed(() => {
  switch (props.size) {
    case 'sm':
      return 'h-8 px-2.5 text-xs';
    case 'lg':
      return 'h-10 px-3.5 text-sm';
    case 'default':
    default:
      return 'h-9 px-3 text-sm';
  }
});

function onChange(event: Event) {
  const target = event.target as HTMLSelectElement;
  emit('update:modelValue', target.value);
}
</script>

<template>
  <select
    v-bind="$attrs"
    :value="modelValue ?? ''"
    class="w-full rounded-lg bg-white/80 text-slate-900 border transition-[color,background-color,border-color,box-shadow] duration-150 focus:outline-none focus:bg-white disabled:opacity-50 disabled:cursor-not-allowed cursor-pointer"
    :class="[
      sizeClass,
      mono ? 'font-mono' : '',
      error
        ? 'border-rose-400 focus:border-rose-500 focus:ring-3 focus:ring-rose-500/15'
        : 'border-slate-200/90 hover:border-slate-300 focus:border-orange-500 focus:ring-3 focus:ring-orange-500/15',
      props.class,
    ]"
    @change="onChange"
  >
    <slot />
  </select>
</template>
