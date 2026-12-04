<script setup lang="ts">
const props = withDefaults(
  defineProps<{
    modelValue: string;
    options: Array<{ value: string; label: string }>;
    size?: 'sm' | 'md';
    ariaLabel?: string;
  }>(),
  {
    size: 'md',
    ariaLabel: '选项切换',
  }
);

const emit = defineEmits<{
  (e: 'update:modelValue', val: string): void;
}>();
</script>

<template>
  <div
    role="radiogroup"
    :aria-label="props.ariaLabel"
    class="inline-flex items-center rounded-lg bg-slate-900/[0.06] p-0.5 border border-slate-900/[0.05]"
  >
    <button
      v-for="opt in options"
      :key="opt.value"
      type="button"
      role="radio"
      :aria-checked="modelValue === opt.value"
      class="rounded-md font-medium transition-all duration-150 cursor-pointer whitespace-nowrap"
      :class="[
        size === 'sm' ? 'px-2 py-0.5 text-[11px]' : 'px-3 py-1 text-xs',
        modelValue === opt.value
          ? 'bg-white text-slate-900 shadow-2xs ring-1 ring-slate-900/[0.06] font-semibold'
          : 'text-slate-600 hover:text-slate-900',
      ]"
      @click="emit('update:modelValue', opt.value)"
    >
      {{ opt.label }}
    </button>
  </div>
</template>
