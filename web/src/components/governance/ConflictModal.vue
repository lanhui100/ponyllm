<script setup lang="ts">
import Icons from '../ui/Icons.vue';
import UiButton from '../ui/UiButton.vue';
import UiModal from '../ui/UiModal.vue';

defineProps<{
  show: boolean;
}>();

const emit = defineEmits<{
  (e: 'refresh'): void;
  (e: 'close'): void;
}>();
</script>

<template>
  <UiModal :open="show" max-width="md" @close="emit('close')">
    <div class="p-5 border-b border-[var(--border-row)] flex items-center justify-between">
      <h3 class="text-sm font-semibold text-[var(--status-danger-fg)] flex items-center gap-2">
        <Icons name="lock" size="16" />
        网关配置刚被改过，提交没成功
      </h3>
    </div>
    <div class="p-5 space-y-3 text-sm text-[var(--text-secondary)] leading-relaxed">
      <div class="p-3 bg-[var(--status-danger-bg)] border border-[var(--status-danger-border)] rounded-xl text-[var(--status-danger-fg)] text-xs leading-relaxed">
        你操作的同时，网关配置发生了变化——通常是系统在后台自动续期了密钥，
        也可能是另一个管理页面做了修改。你填的内容都还在，不用重填。
      </div>
      <p>
        点“刷新数据”拿到最新配置后，再点一次保存即可。
      </p>
    </div>
    <div class="p-4 bg-[var(--surface-inset)] border-t border-[var(--border-row)] flex items-center justify-end gap-2">
      <UiButton
        variant="ghost"
        size="sm"
        data-testid="close-conflict-modal-btn"
        @click="emit('close')"
      >
        取消
      </UiButton>
      <UiButton
        variant="default"
        size="sm"
        data-testid="refresh-config-btn"
        @click="emit('refresh')"
      >
        刷新数据
      </UiButton>
    </div>
  </UiModal>
</template>
