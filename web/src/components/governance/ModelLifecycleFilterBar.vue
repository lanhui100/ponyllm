<script setup lang="ts">
defineProps<{
  modelValue: 'all' | 'inactive' | 'expiring';
  totalCount: number;
  inactiveCount: number;
  expiringOrExpiredCount: number;
}>();

const emit = defineEmits<{
  (e: 'update:modelValue', value: 'all' | 'inactive' | 'expiring'): void;
}>();
</script>

<template>
  <div
    v-if="inactiveCount > 0 || expiringOrExpiredCount > 0"
    class="flex flex-wrap items-center gap-1.5 px-2 pb-1.5 text-xs"
    data-testid="model-lifecycle-filters"
  >
    <button
      type="button"
      data-testid="filter-models-all"
      class="px-2 py-0.5 rounded-md border transition-colors cursor-pointer"
      :class="modelValue === 'all' ? 'bg-slate-900 text-white border-slate-900' : 'bg-white/70 text-slate-600 border-slate-200 hover:border-slate-300'"
      @click="emit('update:modelValue', 'all')"
    >
      全部 ({{ totalCount }})
    </button>
    <button
      v-if="inactiveCount > 0"
      type="button"
      data-testid="filter-models-inactive"
      class="px-2 py-0.5 rounded-md border transition-colors cursor-pointer"
      :class="modelValue === 'inactive' ? 'bg-rose-600 text-white border-rose-600' : 'bg-rose-50 text-rose-700 border-rose-200 hover:border-rose-300'"
      @click="emit('update:modelValue', 'inactive')"
    >
      仅失活 ({{ inactiveCount }})
    </button>
    <button
      v-if="expiringOrExpiredCount > 0"
      type="button"
      data-testid="filter-models-expiring"
      class="px-2 py-0.5 rounded-md border transition-colors cursor-pointer"
      :class="modelValue === 'expiring' ? 'bg-amber-600 text-white border-amber-600' : 'bg-amber-50 text-amber-800 border-amber-200 hover:border-amber-300'"
      @click="emit('update:modelValue', 'expiring')"
    >
      限时/已过期 ({{ expiringOrExpiredCount }})
    </button>
  </div>
</template>
