<script setup lang="ts">
defineProps<{
  title: string;
  description?: string;
  class?: string;
}>();
</script>

<template>
  <div
    class="flex flex-col sm:flex-row sm:items-center justify-between gap-4 mb-6 shrink-0"
    :class="$props.class"
  >
    <div class="min-w-0">
      <h1 class="text-2xl font-bold tracking-[-0.025em] text-[var(--text-primary)] flex items-center gap-2.5">
        <span>{{ title }}</span>
        <slot name="badge" />
      </h1>
      <p v-if="description" class="text-sm text-[var(--text-secondary)] mt-1">
        {{ description }}
      </p>
    </div>
    <div v-if="$slots.actions" class="flex items-center gap-2 self-start sm:self-auto shrink-0">
      <slot name="actions" />
    </div>
  </div>
</template>
