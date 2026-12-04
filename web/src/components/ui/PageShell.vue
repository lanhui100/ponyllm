<script setup lang="ts">
withDefaults(
  defineProps<{
    width?: 'standard' | 'wide';
  }>(),
  {
    width: 'standard',
  }
);
</script>

<template>
  <main
    class="w-full mx-auto px-4 sm:px-6 lg:px-8 py-7"
    :class="width === 'wide' ? 'max-w-[1536px]' : 'max-w-[1280px]'"
  >
    <slot />
  </main>
</template>
