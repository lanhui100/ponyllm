<script setup lang="ts">
import { ref } from 'vue';
import UiButton from './ui/UiButton.vue';
import UiInput from './ui/UiInput.vue';
import { useSessionStore } from '../stores/session';

const session = useSessionStore();

const oldPassword = ref('');
const newPassword = ref('');
const confirmPassword = ref('');
const error = ref('');
const submitting = ref(false);

function validateClient(pw: string): string | null {
  if (pw.length < 12) return '新密码长度至少为 12 位。';
  const classes = [
    /[A-Z]/.test(pw),
    /[a-z]/.test(pw),
    /[0-9]/.test(pw),
    /[^A-Za-z0-9]/.test(pw),
  ].filter(Boolean).length;
  if (classes < 3) return '新密码需至少包含大写字母、小写字母、数字、特殊符号中的 3 类。';
  return null;
}

async function submit(): Promise<void> {
  if (submitting.value) return;
  error.value = '';
  if (!oldPassword.value || !newPassword.value) {
    error.value = '请填写当前密码与新密码。';
    return;
  }
  if (newPassword.value === oldPassword.value) {
    error.value = '新密码不能与当前密码相同。';
    return;
  }
  const strengthErr = validateClient(newPassword.value);
  if (strengthErr) {
    error.value = strengthErr;
    return;
  }
  if (newPassword.value !== confirmPassword.value) {
    error.value = '两次输入的新密码不一致。';
    return;
  }

  submitting.value = true;
  try {
    const { changeUserPassword } = await import('../lib/userApi');
    const resp = await changeUserPassword(oldPassword.value, newPassword.value);
    if (resp?.access_token) {
      session.loginWithJwt(resp.access_token, session.role, false, session.permissions);
    } else {
      session.logout();
      window.location.assign('/connect');
    }
    oldPassword.value = '';
    newPassword.value = '';
    confirmPassword.value = '';
  } catch (err) {
    error.value = (err as Error)?.message ?? '密码修改失败，请重试。';
  } finally {
    submitting.value = false;
  }
}

async function handleLogout(): Promise<void> {
  const { logoutUser } = await import('../lib/userApi');
  await logoutUser().catch(() => {});
  session.logout();
  window.location.assign('/connect');
}
</script>

<template>
  <div
    class="fixed inset-0 z-50 flex items-center justify-center bg-[var(--backdrop-overlay)] backdrop-blur-sm p-4 pony-modal-backdrop"
    role="dialog"
    aria-modal="true"
    aria-labelledby="force-pw-title"
  >
    <div class="glass-overlay w-full max-w-md p-6 space-y-4 pony-modal-panel">
      <div class="space-y-1">
        <h2 id="force-pw-title" class="text-lg font-semibold text-[var(--text-primary)]">
          需要立即重置密码
        </h2>
        <p class="text-xs text-[var(--text-secondary)] leading-relaxed">
          检测到当前账号使用的是初始密码或管理员重置密码。出于安全考虑，在完成密码修改前无法访问控制台。
        </p>
      </div>

      <div
        v-if="error"
        role="alert"
        class="rounded-xl border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] px-3 py-2 text-xs text-[var(--status-danger-fg)]"
      >
        {{ error }}
      </div>

      <form class="space-y-3" @submit.prevent="submit">
        <div>
          <label for="fpc-old" class="block text-xs font-medium text-[var(--text-secondary)] mb-1">当前密码</label>
          <UiInput
            id="fpc-old"
            v-model="oldPassword"
            type="password"
            size="lg"
            autocomplete="current-password"
            placeholder="请输入当前初始密码"
          />
        </div>
        <div>
          <label for="fpc-new" class="block text-xs font-medium text-[var(--text-secondary)] mb-1">新密码</label>
          <UiInput
            id="fpc-new"
            v-model="newPassword"
            type="password"
            size="lg"
            autocomplete="new-password"
            placeholder="至少 12 位，含大小写/数字/符号中至少 3 类"
          />
        </div>
        <div>
          <label for="fpc-confirm" class="block text-xs font-medium text-[var(--text-secondary)] mb-1">确认新密码</label>
          <UiInput
            id="fpc-confirm"
            v-model="confirmPassword"
            type="password"
            size="lg"
            autocomplete="new-password"
            placeholder="再次输入新密码"
          />
        </div>

        <div class="flex items-center justify-between pt-2 gap-3">
          <UiButton type="button" variant="ghost" @click="handleLogout">
            退出登录
          </UiButton>
          <UiButton type="submit" variant="default" :disabled="submitting">
            {{ submitting ? '正在保存...' : '确认修改并继续' }}
          </UiButton>
        </div>
      </form>
    </div>
  </div>
</template>
