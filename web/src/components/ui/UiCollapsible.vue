<script setup lang="ts">
defineProps<{
  open: boolean;
}>();
</script>

<template>
  <Transition
    enter-active-class="grid transition-[grid-template-rows,opacity,transform] duration-200 ease-out"
    leave-active-class="grid transition-[grid-template-rows,opacity,transform] duration-180 ease-in"
    enter-from-class="grid-rows-[0fr] opacity-0 -translate-y-1"
    enter-to-class="grid-rows-[1fr] opacity-100 translate-y-0"
    leave-from-class="grid-rows-[1fr] opacity-100 translate-y-0"
    leave-to-class="grid-rows-[0fr] opacity-0 -translate-y-1"
  >
    <div v-show="open" class="grid" :data-open="open ? 'true' : 'false'">
      <div class="min-h-0 overflow-hidden">
        <slot />
      </div>
    </div>
  </Transition>
</template>
