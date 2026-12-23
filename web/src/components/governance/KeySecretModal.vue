<script setup lang="ts">
import { ref } from 'vue';
import type { CreateKeyResponse } from '../../types/admin';
import Icons from '../ui/Icons.vue';
import UiBadge from '../ui/UiBadge.vue';
import UiButton from '../ui/UiButton.vue';
import UiInput from '../ui/UiInput.vue';
import UiModal from '../ui/UiModal.vue';

const props = defineProps<{
  keyResult: CreateKeyResponse | null;
}>();

const emit = defineEmits<{
  (e: 'close'): void;
}>();

const copied = ref(false);

async function copySecret() {
  if (!props.keyResult) return;
  try {
    await navigator.clipboard.writeText(props.keyResult.api_key);
    copied.value = true;
    setTimeout(() => {
      copied.value = false;
    }, 1600);
  } catch {
    // Fallback
  }
}

function handleClose() {
  copied.value = false;
  emit('close');
}
</script>

<template>
  <UiModal :open="!!keyResult" max-width="lg" :close-on-backdrop="false" @close="handleClose">
    <template v-if="keyResult">
      <div class="p-5 border-b border-[var(--border-row)] flex items-center justify-between">
        <h3 class="text-sm font-semibold text-[var(--text-primary)] flex items-center gap-2">
          <Icons name="key" size="16" class="text-[var(--accent-primary)]" />
          API 密钥创建成功
        </h3>
        <UiBadge variant="success" dot>仅展示一次</UiBadge>
      </div>
      <div class="p-5 space-y-4 text-sm">
        <div class="p-3 bg-[var(--status-warning-bg)] border border-[var(--status-warning-border)] rounded-xl text-[var(--status-warning-fg)] leading-relaxed text-xs">
          <strong class="font-medium">安全提示：</strong>
          密钥明文仅在创建瞬间展示一次，网关后续仅回显脱敏掩码，且绝不持久化在浏览器中。请立即复制并妥善保管！
        </div>
        <div>
          <label class="block text-xs font-medium text-[var(--text-secondary)] mb-1.5">
            明文凭证 (ID: {{ keyResult.id }})
          </label>
          <div class="flex items-center gap-2">
            <UiInput
              type="text"
              readonly
              mono
              :model-value="keyResult.api_key"
              class="flex-1 select-all bg-[var(--surface-inset)]"
              data-testid="plaintext-key-input"
            />
            <UiButton
              variant="outline"
              size="sm"
              class="min-w-[80px] transition-colors"
              :class="
                copied
                  ? 'border-[var(--status-success-border)] bg-[var(--status-success-bg)] text-[var(--status-success-fg)]'
                  : ''
              "
              data-testid="copy-secret-btn"
              @click="copySecret"
            >
              <Icons :name="copied ? 'check' : 'copy'" size="14" />
              <span>{{ copied ? '已复制' : '复制' }}</span>
            </UiButton>
          </div>
        </div>
      </div>
      <div class="p-4 bg-[var(--surface-inset)] border-t border-[var(--border-row)] flex items-center justify-end">
        <UiButton
          variant="default"
          size="sm"
          data-testid="close-key-modal-btn"
          @click="handleClose"
        >
          我已保存，关闭并销毁明文
        </UiButton>
      </div>
    </template>
  </UiModal>
</template>
