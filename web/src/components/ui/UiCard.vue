<script setup lang="ts">
defineProps<{
  class?: string;
}>();
</script>

<template>
  <div
    class="swiss-card transition-all duration-200"
    :class="$props.class"
  >
    <slot />
  </div>
</template>
