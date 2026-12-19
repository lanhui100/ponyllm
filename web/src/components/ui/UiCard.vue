<script setup lang="ts">
defineProps<{
  class?: string;
}>();
</script>

<template>
  <div
    class="swiss-card transition-[box-shadow,border-color,transform] duration-200"
    :class="$props.class"
  >
    <slot />
  </div>
</template>
