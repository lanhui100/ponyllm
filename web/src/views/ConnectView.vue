<script setup lang="ts">
import { ref } from 'vue';
import { useRouter } from 'vue-router';
import PonyLogo from '../components/ui/PonyLogo.vue';
import UiButton from '../components/ui/UiButton.vue';
import { useSessionStore } from '../stores/session';
import { useToastStore } from '../stores/toast';

const router = useRouter();
const session = useSessionStore();
const toast = useToastStore();

const username = ref('admin');
const password = ref('ponyllm-demo');
const submitting = ref(false);
const errorMsg = ref('');

async function handleLogin() {
  errorMsg.value = '';
  if (!username.value.trim() || !password.value) {
    errorMsg.value = '请输入用户名和密码';
    return;
  }
  submitting.value = true;
  try {
    const res = await session.login(username.value.trim(), password.value);
    if (res.ok) {
      toast.success('已连接至 PonyLLM 网关控制台');
      await router.push('/dashboard');
    } else {
      errorMsg.value = res.error || '登录失败';
    }
  } finally {
    submitting.value = false;
  }
}
</script>

<template>
  <div class="min-h-screen flex items-center justify-center px-4 py-12">
    <div class="swiss-card w-full max-w-md p-8 space-y-6">
      <div class="flex flex-col items-center text-center space-y-2.5">
        <PonyLogo :size="44" />
        <h1 class="text-xl font-bold text-slate-900 tracking-tight">连接 PonyLLM 网关</h1>
        <p class="text-sm text-slate-500">使用控制台账号登录以管理多协议路由、算力池与实时遥测</p>
      </div>

      <form class="space-y-4" @submit.prevent="handleLogin">
        <div>
          <label for="login-username" class="block text-sm font-medium text-slate-700 mb-1">用户名</label>
          <input
            id="login-username"
            v-model="username"
            type="text"
            autocomplete="username"
            required
            class="w-full rounded-lg border border-slate-200 bg-white/90 px-3.5 py-2 text-sm text-slate-900 focus:outline-hidden focus:ring-2 focus:ring-slate-900/15"
          />
        </div>

        <div>
          <label for="login-password" class="block text-sm font-medium text-slate-700 mb-1">密码</label>
          <input
            id="login-password"
            v-model="password"
            type="password"
            autocomplete="current-password"
            required
            class="w-full rounded-lg border border-slate-200 bg-white/90 px-3.5 py-2 text-sm text-slate-900 focus:outline-hidden focus:ring-2 focus:ring-slate-900/15"
          />
        </div>

        <div
          v-if="errorMsg"
          class="px-3 py-2 rounded-lg bg-rose-50 border border-rose-200 text-xs text-rose-700 font-medium"
        >
          {{ errorMsg }}
        </div>

        <UiButton
          type="submit"
          variant="primary"
          size="lg"
          :disabled="submitting"
          class="w-full"
        >
          {{ submitting ? '连接中...' : '进入控制台' }}
        </UiButton>
      </form>

      <div class="text-center text-xs text-slate-500 pt-2 border-t border-slate-200/60">
        默认本地演示账号：<span class="font-mono text-slate-700">admin / ponyllm-demo</span>
      </div>
    </div>
  </div>
</template>
