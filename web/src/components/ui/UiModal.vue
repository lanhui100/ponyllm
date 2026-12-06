<script setup lang="ts">
import { computed, onMounted, onBeforeUnmount } from 'vue';

const props = withDefaults(
  defineProps<{
    open: boolean;
    maxWidth?: 'sm' | 'md' | 'lg' | 'xl';
    closeOnBackdrop?: boolean;
    closeOnEsc?: boolean;
    testid?: string;
    ariaLabelledby?: string;
  }>(),
  {
    maxWidth: 'md',
    closeOnBackdrop: true,
    closeOnEsc: true,
    testid: undefined,
    ariaLabelledby: undefined,
  }
);

const emit = defineEmits<{
  (e: 'close'): void;
}>();

const widthClass = computed(() => {
  switch (props.maxWidth) {
    case 'sm':
      return 'max-w-sm';
    case 'lg':
      return 'max-w-lg';
    case 'xl':
      return 'max-w-xl';
    case 'md':
    default:
      return 'max-w-md';
  }
});

function onKeydown(event: KeyboardEvent) {
  if (props.open && props.closeOnEsc && event.key === 'Escape') {
    emit('close');
  }
}

function onBackdropClick() {
  if (props.closeOnBackdrop) {
    emit('close');
  }
}

onMounted(() => {
  window.addEventListener('keydown', onKeydown);
});

onBeforeUnmount(() => {
  window.removeEventListener('keydown', onKeydown);
});
</script>

<template>
  <Teleport to="body">
    <div
      v-if="open"
      class="pony-modal-backdrop fixed inset-0 z-50 flex items-center justify-center p-4 bg-slate-950/28 backdrop-blur-xs"
      :data-testid="testid"
      @click="onBackdropClick"
    >
      <div
        role="dialog"
        aria-modal="true"
        :aria-labelledby="ariaLabelledby"
        class="pony-modal-panel glass-overlay w-full overflow-hidden"
        :class="widthClass"
        @click.stop
      >
        <slot />
      </div>
    </div>
  </Teleport>
</template>
