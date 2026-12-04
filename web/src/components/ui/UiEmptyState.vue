<script setup lang="ts">
import Icons from './Icons.vue';

withDefaults(
  defineProps<{
    icon?: 'info' | 'key' | 'server' | 'database' | 'sparkles' | 'lock';
    title: string;
    description?: string;
    compact?: boolean;
  }>(),
  {
    icon: 'info',
    description: undefined,
    compact: false,
  }
);
</script>

<template>
  <div
    class="flex flex-col items-center justify-center text-center"
    :class="compact ? 'py-7 px-4' : 'py-12 px-6'"
  >
    <div class="w-10 h-10 rounded-full bg-slate-900/[0.04] border border-slate-900/[0.06] text-slate-400 flex items-center justify-center mb-3">
      <Icons :name="icon" size="18" />
    </div>
    <p class="text-sm font-medium text-slate-700">{{ title }}</p>
    <p v-if="description" class="text-xs text-slate-500 mt-1 max-w-sm leading-relaxed">
      {{ description }}
    </p>
    <div v-if="$slots.actions" class="mt-4">
      <slot name="actions" />
    </div>
  </div>
</template>
