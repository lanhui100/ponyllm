<script setup lang="ts">
import { computed } from 'vue';
import { useToast, type ToastType } from '../../composables/useToast';
import Icons from './Icons.vue';
import UiButton from './UiButton.vue';

const props = withDefaults(
  defineProps<{
    // 兼容原有单条 message 属性传参
    message?: string | null;
    type?: ToastType;
  }>(),
  {
    message: null,
    type: 'info',
  }
);

const { currentToast, dismissToast, handleConfirmAction } = useToast();

// 活动的通知项，优先取全局状态，降级取 props.message
const activeItem = computed(() => {
  if (currentToast.value) {
    return currentToast.value;
  }
  if (props.message) {
    return {
      id: 'prop-toast',
      type: props.type || 'info',
      message: props.message,
      closable: true,
      isConfirm: false,
    };
  }
  return null;
});

const isConfirm = computed(() => activeItem.value?.isConfirm === true);

const typeConfig = computed(() => {
  const type = activeItem.value?.type || 'info';
  switch (type) {
    case 'success':
      return {
        icon: 'check' as const,
        iconWrap: 'bg-[var(--status-success-bg)] text-[var(--status-success-fg)] border border-[var(--status-success-border)]',
        accentBar: 'bg-[var(--status-success-dot)]',
        title: '操作成功',
      };
    case 'error':
      return {
        icon: 'cross' as const,
        iconWrap: 'bg-[var(--status-danger-bg)] text-[var(--status-danger-fg)] border border-[var(--status-danger-border)]',
        accentBar: 'bg-[var(--status-danger-dot)]',
        title: '发生错误',
      };
    case 'warning':
      return {
        icon: 'warning' as const,
        iconWrap: 'bg-[var(--status-warning-bg)] text-[var(--status-warning-fg)] border border-[var(--status-warning-border)]',
        accentBar: 'bg-[var(--status-warning-dot)]',
        title: '提示警告',
      };
    case 'info':
    default:
      return {
        icon: 'info' as const,
        iconWrap: 'bg-[var(--status-info-bg)] text-[var(--status-info-fg)] border border-[var(--status-info-border)]',
        accentBar: 'bg-[var(--accent-primary)]',
        title: '系统通知',
      };
  }
});
</script>

<template>
  <!-- 遮罩层 (二次确认弹窗模式提供温和半透明毛玻璃背景) -->
  <Transition name="pony-overlay">
    <div
      v-if="activeItem && isConfirm"
      class="fixed inset-0 z-50 bg-[var(--backdrop-overlay)] backdrop-blur-xs transition-opacity"
      data-testid="toast-overlay"
      @click="handleConfirmAction(false)"
    />
  </Transition>

  <!-- 轻提示 Toast 落屏幕右下角；二次确认 Confirm 居中 -->
  <Transition :name="isConfirm ? 'pony-toast-center' : 'pony-toast-corner'">
    <div
      v-if="activeItem"
      class="fixed z-60 select-none pointer-events-auto"
      :class="[
        isConfirm
          ? 'top-1/2 left-1/2 -translate-x-1/2 -translate-y-1/2 w-[90vw] max-w-md'
          : 'bottom-6 right-6 min-w-[280px] w-auto max-w-[min(32rem,calc(100vw-3rem))]',
      ]"
      data-testid="ui-toast"
      role="alert"
    >
      <!-- 手动关闭按钮 -->
      <button
        v-if="activeItem.closable && !isConfirm"
        type="button"
        class="absolute top-2.5 right-2.5 w-5 h-5 flex items-center justify-center rounded-full text-[var(--text-muted)] hover:text-[var(--text-primary)] hover:bg-[var(--surface-hover)] transition-colors cursor-pointer border-0 outline-none p-0 z-20"
        aria-label="关闭通知"
        data-testid="toast-close-btn"
        @click="dismissToast(activeItem.id)"
      >
        <Icons name="cross" size="11" />
      </button>

      <div
        class="glass-overlay relative overflow-hidden p-4 pl-5 transition-[opacity,transform] text-[var(--text-primary)]"
      >
        <!-- 左侧克制 3px 语义指示线 -->
        <div
          class="absolute inset-y-0 left-0 w-[3px] pointer-events-none"
          :class="typeConfig.accentBar"
          aria-hidden="true"
        />

        <div class="relative flex items-start gap-3">
          <!-- 统一语义图标卡座 -->
          <div
            class="w-7 h-7 rounded-lg flex items-center justify-center shrink-0 transition-transform duration-200"
            :class="typeConfig.iconWrap"
            data-testid="toast-icon-wrap"
          >
            <Icons :name="typeConfig.icon" size="15" />
          </div>

          <!-- 内容主体 -->
          <div class="flex-1 pt-0.5 min-w-0 pr-5">
            <h4
              v-if="activeItem.title || isConfirm"
              class="text-[13px] font-semibold text-[var(--text-primary)] tracking-tight mb-0.5 flex items-center gap-2"
              data-testid="toast-title"
            >
              {{ activeItem.title || typeConfig.title }}
            </h4>
            <div
              class="text-[13px] font-normal text-[var(--text-secondary)] leading-relaxed break-words"
              data-testid="toast-message"
            >
              {{ activeItem.message }}
            </div>
          </div>
        </div>

        <!-- 二次确认交互按钮组 -->
        <div
          v-if="isConfirm"
          class="mt-4 pt-3.5 border-t border-[var(--border-row)] flex items-center justify-end gap-2"
          data-testid="toast-confirm-actions"
        >
          <UiButton
            variant="ghost"
            size="sm"
            class="px-3.5"
            data-testid="toast-cancel-btn"
            @click="handleConfirmAction(false)"
          >
            {{ activeItem.cancelText || '取消' }}
          </UiButton>
          <UiButton
            :variant="activeItem.variant || 'destructive'"
            size="sm"
            class="px-4 font-semibold"
            data-testid="toast-ok-btn"
            @click="handleConfirmAction(true)"
          >
            {{ activeItem.confirmText || '确定' }}
          </UiButton>
        </div>
      </div>
    </div>
  </Transition>
</template>

<style scoped>
.pony-toast-center-enter-active {
  transition: opacity 0.22s cubic-bezier(0.16, 1, 0.3, 1), transform 0.22s cubic-bezier(0.16, 1, 0.3, 1);
}
.pony-toast-center-leave-active {
  transition: opacity 0.18s cubic-bezier(0.4, 0, 1, 1), transform 0.18s cubic-bezier(0.4, 0, 1, 1);
}
.pony-toast-center-enter-from {
  opacity: 0;
  transform: translate(-50%, -46%) scale(0.95);
}
.pony-toast-center-leave-to {
  opacity: 0;
  transform: translate(-50%, -48%) scale(0.97);
}

.pony-toast-corner-enter-active {
  transition: opacity 0.22s cubic-bezier(0.16, 1, 0.3, 1), transform 0.22s cubic-bezier(0.16, 1, 0.3, 1);
}
.pony-toast-corner-leave-active {
  transition: opacity 0.18s cubic-bezier(0.4, 0, 1, 1), transform 0.18s cubic-bezier(0.4, 0, 1, 1);
}
.pony-toast-corner-enter-from {
  opacity: 0;
  transform: translate(12px, 8px) scale(0.97);
}
.pony-toast-corner-leave-to {
  opacity: 0;
  transform: translate(8px, 4px) scale(0.98);
}

.pony-overlay-enter-active,
.pony-overlay-leave-active {
  transition: opacity 0.2s ease;
}
.pony-overlay-enter-from,
.pony-overlay-leave-to {
  opacity: 0;
}
</style>
