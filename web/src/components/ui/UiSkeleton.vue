<script setup lang="ts">
import { computed } from 'vue';

const props = withDefaults(
  defineProps<{
    variant?: 'text' | 'rect' | 'circle';
    width?: string;
    height?: string;
    radius?: string;
  }>(),
  {
    variant: 'text',
    width: '100%',
    height: '14px',
    radius: '4px',
  }
);

const styleObj = computed(() => ({
  width: props.width,
  height: props.height,
  borderRadius: props.variant === 'circle' ? '9999px' : props.radius,
}));
</script>

<template>
  <div
    class="bg-slate-200/80 animate-pulse shrink-0"
    :style="styleObj"
    aria-hidden="true"
  />
</template>
