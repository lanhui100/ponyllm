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
      return 'bg-slate-500/[0.08] text-slate-700 border border-slate-500/15';
    case 'success':
      return 'bg-emerald-500/[0.12] text-emerald-800 border border-emerald-500/20';
    case 'warning':
      return 'bg-amber-500/[0.14] text-amber-800 border border-amber-500/25';
    case 'destructive':
      return 'bg-rose-500/[0.12] text-rose-800 border border-rose-500/20';
    case 'teal':
      return 'bg-teal-500/[0.12] text-teal-800 border border-teal-500/20';
    case 'outline':
      return 'bg-white/75 text-slate-700 border border-slate-300/80';
    case 'default':
    default:
      return 'bg-slate-900/[0.06] text-slate-800 border border-slate-900/[0.08]';
  }
});

const dotClass = computed(() => {
  switch (props.variant) {
    case 'success':
      return 'bg-emerald-500';
    case 'warning':
      return 'bg-amber-500';
    case 'destructive':
      return 'bg-rose-500';
    case 'teal':
      return 'bg-teal-500';
    default:
      return 'bg-slate-500';
  }
});
</script>

<template>
  <span
    class="inline-flex items-center gap-1.5 px-2 py-0.5 rounded-md text-xs font-medium leading-snug tracking-normal"
    :class="[variantClass, props.class]"
  >
    <span v-if="dot" class="w-1.5 h-1.5 rounded-full shrink-0" :class="dotClass" aria-hidden="true" />
    <slot />
  </span>
</template>
