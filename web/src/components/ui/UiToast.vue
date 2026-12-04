<script setup lang="ts">
import { useToastStore } from '../../stores/toast';
import Icons from './Icons.vue';
import UiButton from './UiButton.vue';

const store = useToastStore();
</script>

<template>
  <!-- Bottom-right glassmorphism toast stack -->
  <div
    class="fixed bottom-5 right-5 z-[1100] flex flex-col gap-2.5 max-w-sm w-full pointer-events-none"
    aria-live="polite"
  >
    <div
      v-for="item in store.toasts"
      :key="item.id"
      class="pointer-events-auto flex items-center justify-between gap-3 px-4 py-3 rounded-xl bg-white/90 backdrop-blur-md border shadow-lg text-sm font-medium text-slate-800"
      :class="{
        'border-emerald-200': item.kind === 'success',
        'border-rose-200': item.kind === 'error',
        'border-amber-200': item.kind === 'warning',
        'border-slate-200': item.kind === 'info',
      }"
    >
      <div class="flex items-center gap-2.5 min-w-0">
        <Icons
          :name="item.kind === 'success' ? 'check' : item.kind === 'error' || item.kind === 'warning' ? 'warning' : 'sparkles'"
          size="16"
          :class="{
            'text-emerald-600 shrink-0': item.kind === 'success',
            'text-rose-600 shrink-0': item.kind === 'error',
            'text-amber-600 shrink-0': item.kind === 'warning',
            'text-sky-600 shrink-0': item.kind === 'info',
          }"
        />
        <span class="truncate">{{ item.message }}</span>
      </div>
      <button
        type="button"
        class="text-slate-400 hover:text-slate-700 p-0.5 cursor-pointer"
        aria-label="关闭通知"
        @click="store.dismiss(item.id)"
      >
        <Icons name="cross" size="14" />
      </button>
    </div>
  </div>

  <!-- Centered confirmation dialog -->
  <div
    v-if="store.confirmState.open"
    class="fixed inset-0 z-[1200] bg-slate-900/35 backdrop-blur-xs flex items-center justify-center p-4"
    @click="store.resolveConfirm(false)"
  >
    <div
      class="bg-white/95 backdrop-blur-xl rounded-2xl border border-slate-200 shadow-2xl max-w-md w-full p-6 space-y-4"
      role="dialog"
      aria-modal="true"
      @click.stop
    >
      <h3 class="text-base font-bold text-slate-900">{{ store.confirmState.title }}</h3>
      <p class="text-sm text-slate-600 leading-relaxed">{{ store.confirmState.message }}</p>
      <div class="flex items-center justify-end gap-2.5 pt-2">
        <UiButton variant="secondary" size="sm" @click="store.resolveConfirm(false)">取消</UiButton>
        <UiButton
          :variant="store.confirmState.danger ? 'danger' : 'primary'"
          size="sm"
          @click="store.resolveConfirm(true)"
        >
          {{ store.confirmState.confirmLabel }}
        </UiButton>
      </div>
    </div>
  </div>
</template>
