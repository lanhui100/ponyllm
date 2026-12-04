import { defineStore } from 'pinia';
import { ref } from 'vue';

export type ToastKind = 'success' | 'error' | 'info' | 'warning';

export interface ToastItem {
  id: number;
  kind: ToastKind;
  message: string;
}

export interface ConfirmState {
  open: boolean;
  title: string;
  message: string;
  confirmLabel: string;
  danger: boolean;
  resolve?: (confirmed: boolean) => void;
}

let nextId = 1;

export const useToastStore = defineStore('toast', () => {
  const toasts = ref<ToastItem[]>([]);
  const confirmState = ref<ConfirmState>({
    open: false,
    title: '',
    message: '',
    confirmLabel: '确认',
    danger: false,
  });

  function push(kind: ToastKind, message: string, durationMs = 3200) {
    const id = nextId++;
    toasts.value.push({ id, kind, message });
    if (durationMs > 0) {
      setTimeout(() => {
        dismiss(id);
      }, durationMs);
    }
  }

  function dismiss(id: number) {
    toasts.value = toasts.value.filter((t) => t.id !== id);
  }

  function success(message: string) {
    push('success', message);
  }

  function error(message: string) {
    push('error', message, 4500);
  }

  function info(message: string) {
    push('info', message);
  }

  function warning(message: string) {
    push('warning', message, 4000);
  }

  function confirm(opts: {
    title: string;
    message: string;
    confirmLabel?: string;
    danger?: boolean;
  }): Promise<boolean> {
    return new Promise((resolve) => {
      confirmState.value = {
        open: true,
        title: opts.title,
        message: opts.message,
        confirmLabel: opts.confirmLabel ?? '确认',
        danger: opts.danger ?? false,
        resolve,
      };
    });
  }

  function resolveConfirm(result: boolean) {
    const resolver = confirmState.value.resolve;
    confirmState.value.open = false;
    confirmState.value.resolve = undefined;
    if (resolver) resolver(result);
  }

  return {
    toasts,
    confirmState,
    push,
    dismiss,
    success,
    error,
    info,
    warning,
    confirm,
    resolveConfirm,
  };
});
