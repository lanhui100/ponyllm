<script setup lang="ts">
import { ref } from 'vue';

export interface SegmentedOption {
  value: string;
  label: string;
  testid?: string;
}

const props = withDefaults(
  defineProps<{
    modelValue: string;
    options: SegmentedOption[];
    size?: 'sm' | 'default';
    ariaLabel?: string;
    class?: string;
  }>(),
  {
    size: 'default',
    ariaLabel: undefined,
    class: '',
  }
);

const emit = defineEmits<{
  (e: 'update:modelValue', value: string): void;
}>();

const buttonRefs = ref<(HTMLButtonElement | null)[]>([]);

function setButtonRef(el: unknown, idx: number) {
  buttonRefs.value[idx] = el instanceof HTMLButtonElement ? el : null;
}

function onKeydown(event: KeyboardEvent, idx: number) {
  if (event.key !== 'ArrowLeft' && event.key !== 'ArrowRight') return;
  event.preventDefault();
  const delta = event.key === 'ArrowRight' ? 1 : -1;
  const nextIdx = (idx + delta + props.options.length) % props.options.length;
  const nextOpt = props.options[nextIdx];
  if (nextOpt) {
    emit('update:modelValue', nextOpt.value);
    buttonRefs.value[nextIdx]?.focus();
  }
}
</script>

<template>
  <div
    role="group"
    :aria-label="ariaLabel"
    class="segment-track inline-flex items-center"
    :class="props.class"
  >
    <button
      v-for="(opt, idx) in options"
      :key="opt.value"
      :ref="(el) => setButtonRef(el, idx)"
      type="button"
      :data-testid="opt.testid"
      :aria-pressed="modelValue === opt.value"
      class="rounded-md font-medium transition-[color,background-color,box-shadow,transform] duration-150 cursor-pointer select-none focus:outline-none focus-visible:ring-2 focus-visible:ring-orange-500/40"
      :class="[
        size === 'sm' ? 'px-2.5 py-1 text-xs' : 'px-3 py-1 text-xs',
        modelValue === opt.value
          ? 'bg-white text-slate-950 font-semibold shadow-[0_1px_2px_rgba(15,23,42,0.08)] ring-1 ring-slate-900/[0.06]'
          : 'text-slate-600 hover:text-slate-900',
      ]"
      @click="emit('update:modelValue', opt.value)"
      @keydown="onKeydown($event, idx)"
    >
      {{ opt.label }}
    </button>
  </div>
</template>
