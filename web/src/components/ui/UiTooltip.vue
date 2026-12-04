<script setup lang="ts">
import { ref, onUnmounted } from 'vue';

const props = withDefaults(
  defineProps<{
    content: string;
    delay?: number;
  }>(),
  {
    delay: 120,
  }
);

const visible = ref(false);
const triggerRef = ref<HTMLElement | null>(null);
const pos = ref({ top: 0, left: 0 });
let timer: ReturnType<typeof setTimeout> | null = null;

function updatePosition() {
  if (!triggerRef.value || typeof window === 'undefined') return;
  const rect = triggerRef.value.getBoundingClientRect();
  const maxLeft = Math.max(12, window.innerWidth - 320);
  const left = Math.min(maxLeft, Math.max(12, rect.left + rect.width / 2 - 120));
  const top = rect.top > 120 ? rect.top - 10 : rect.bottom + 10;
  pos.value = { top, left };
}

function show() {
  if (timer) clearTimeout(timer);
  timer = setTimeout(() => {
    updatePosition();
    visible.value = true;
  }, props.delay);
}

function hide() {
  if (timer) {
    clearTimeout(timer);
    timer = null;
  }
  visible.value = false;
}

onUnmounted(() => {
  if (timer) clearTimeout(timer);
});
</script>

<template>
  <span
    ref="triggerRef"
    class="inline-flex items-center"
    @mouseenter="show"
    @mouseleave="hide"
    @focusin="show"
    @focusout="hide"
  >
    <slot />
    <Teleport to="body">
      <div
        v-if="visible && content"
        data-testid="ui-tooltip"
        role="tooltip"
        class="fixed z-[9999] max-w-[320px] px-2.5 py-1.5 rounded-lg bg-slate-900/95 text-white text-xs leading-relaxed shadow-lg border border-white/10 pointer-events-none whitespace-pre-line backdrop-blur-md"
        :style="{
          top: `${pos.top}px`,
          left: `${pos.left}px`,
          transform: pos.top > 110 ? 'translateY(-100%)' : 'none',
        }"
      >
        {{ content }}
      </div>
    </Teleport>
  </span>
</template>
