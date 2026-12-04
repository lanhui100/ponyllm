<script setup lang="ts">
import { ref, onMounted } from 'vue';
import NavBar from '../components/NavBar.vue';
import Icons from '../components/ui/Icons.vue';
import UiButton from '../components/ui/UiButton.vue';
import { useToastStore } from '../stores/toast';
import { formatTokenHuman } from '../utils/format';
import type { UserView } from '../types/admin';

const toast = useToastStore();

const users = ref<UserView[]>([]);
const loading = ref(true);
const showCreate = ref(false);
const form = ref({
  username: '',
  name: '',
  role: 'user',
  daily_token_limit: 5_000_000,
});

async function loadUsers() {
  loading.value = true;
  try {
    const res = await fetch('/api/admin/users', { credentials: 'include' });
    if (res.ok) users.value = await res.json();
  } finally {
    loading.value = false;
  }
}

async function createUser() {
  if (!form.value.username.trim()) {
    toast.warning('请填写用户名');
    return;
  }
  const res = await fetch('/api/admin/users', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify({
      username: form.value.username.trim(),
      name: form.value.name.trim() || form.value.username.trim(),
      role: form.value.role,
      daily_token_limit: Number(form.value.daily_token_limit) || null,
    }),
  });
  if (!res.ok) {
    toast.error('创建用户失败');
    return;
  }
  showCreate.value = false;
  form.value.username = '';
  form.value.name = '';
  await loadUsers();
  toast.success('已创建新用户');
}

async function resetUsage(u: UserView) {
  const res = await fetch(`/api/admin/users/${encodeURIComponent(u.id)}/reset-usage`, {
    method: 'POST',
    credentials: 'include',
  });
  if (res.ok) {
    await loadUsers();
    toast.success(`已重置 ${u.username} 的当日配额用量`);
  }
}

async function toggleEnabled(u: UserView) {
  const res = await fetch(`/api/admin/users/${encodeURIComponent(u.id)}`, {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify({ enabled: !u.enabled }),
  });
  if (res.ok) {
    await loadUsers();
    toast.success(u.enabled ? `已停用 ${u.username}` : `已启用 ${u.username}`);
  }
}

function quotaPct(u: UserView): number {
  if (!u.daily_token_limit || u.daily_token_limit <= 0) return 0;
  return Math.min(100, Math.round((u.daily_tokens_used / u.daily_token_limit) * 100));
}

function formatRole(role: string): string {
  const map: Record<string, string> = {
    admin: '管理员',
    user: '普通用户',
  };
  return map[role] || role;
}

onMounted(loadUsers);
</script>

<template>
  <div class="min-h-screen flex flex-col">
    <NavBar />

    <main class="max-w-7xl w-full mx-auto px-4 sm:px-6 lg:px-8 py-6 flex-1">
      <div class="flex flex-wrap items-center justify-between gap-3 mb-5">
        <div>
          <h1 class="text-xl font-bold text-slate-900 tracking-tight">用户与配额治理</h1>
          <p class="text-sm text-slate-500 mt-0.5">管理多租户控制台账号、角色权限与每日 Token 限额</p>
        </div>
        <UiButton variant="primary" size="sm" @click="showCreate = true">
          <Icons name="plus" size="14" />
          <span>新增用户</span>
        </UiButton>
      </div>

      <div class="swiss-card overflow-hidden">
        <div class="overflow-x-auto">
          <table class="w-full text-left border-collapse">
            <thead>
              <tr class="text-xs text-slate-500 border-b border-slate-200/70 bg-white/40">
                <th class="py-3 pl-5 pr-3 font-semibold">用户</th>
                <th class="py-3 px-3 font-semibold">角色 / 状态</th>
                <th class="py-3 px-3 font-semibold">当日 Token 额度</th>
                <th class="py-3 px-3 font-semibold text-right">累计调用</th>
                <th class="py-3 pr-5 pl-3 font-semibold text-right">操作</th>
              </tr>
            </thead>
            <tbody class="divide-y divide-slate-200/50 text-sm">
              <tr v-for="u in users" :key="u.id" class="hover:bg-white/50">
                <td class="py-3 pl-5 pr-3">
                  <div class="font-semibold text-slate-900">{{ u.name }}</div>
                  <div class="font-mono text-xs text-slate-500">@{{ u.username }} · {{ u.token_count }} Keys</div>
                </td>
                <td class="py-3 px-3 whitespace-nowrap">
                  <div class="inline-flex items-center gap-1.5">
                    <span class="px-2 py-0.5 rounded-md text-xs font-medium bg-slate-900/[0.06] text-slate-700">{{ formatRole(u.role) }}</span>
                    <span
                      class="px-2 py-0.5 rounded-md text-xs font-medium"
                      :class="u.enabled ? 'bg-emerald-500/12 text-emerald-800' : 'bg-rose-500/12 text-rose-700'"
                    >
                      {{ u.enabled ? '正常' : '已停用' }}
                    </span>
                  </div>
                </td>
                <td class="py-3 px-3 min-w-[200px]">
                  <div class="flex items-center justify-between text-xs mb-1">
                    <span class="font-mono tabular-nums text-slate-800">{{ formatTokenHuman(u.daily_tokens_used) }}</span>
                    <span class="text-slate-400">
                      <span v-if="u.daily_token_limit" class="font-mono tabular-nums">/ {{ formatTokenHuman(u.daily_token_limit) }}</span>
                      <span v-else>无限制</span>
                    </span>
                  </div>
                  <div v-if="u.daily_token_limit" class="w-full h-1.5 rounded-full bg-slate-200/80 overflow-hidden">
                    <div
                      class="h-full rounded-full transition-all"
                      :class="quotaPct(u) > 85 ? 'bg-rose-500' : quotaPct(u) > 60 ? 'bg-amber-500' : 'bg-teal-600'"
                      :style="{ width: `${quotaPct(u)}%` }"
                    />
                  </div>
                </td>
                <td class="py-3 px-3 text-right text-xs tabular-nums text-slate-700">
                  <span class="font-mono">{{ u.total_requests.toLocaleString() }}</span> 次
                </td>
                <td class="py-3 pr-5 pl-3 text-right whitespace-nowrap">
                  <UiButton variant="ghost" size="sm" @click="resetUsage(u)">重置用量</UiButton>
                  <UiButton variant="ghost" size="sm" @click="toggleEnabled(u)">
                    {{ u.enabled ? '停用' : '启用' }}
                  </UiButton>
                </td>
              </tr>
              <tr v-if="!loading && users.length === 0">
                <td colspan="5" class="py-10 text-center text-sm text-slate-400">暂无用户记录</td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>

      <!-- Create User Modal -->
      <div
        v-if="showCreate"
        class="fixed inset-0 z-50 bg-slate-900/35 backdrop-blur-xs flex items-center justify-center p-4"
        @click="showCreate = false"
      >
        <form
          class="bg-white/95 backdrop-blur-xl rounded-2xl border border-slate-200 shadow-2xl max-w-md w-full p-6 space-y-4"
          @click.stop
          @submit.prevent="createUser"
        >
          <h2 class="text-base font-bold text-slate-900">新增控制台用户</h2>
          <div class="space-y-3">
            <div>
              <label for="user-username" class="block text-sm font-medium text-slate-700 mb-1">用户名</label>
              <input
                id="user-username"
                v-model="form.username"
                type="text"
                required
                placeholder="例如 dev-alice"
                class="w-full rounded-lg border border-slate-200 bg-white px-3 py-2 text-sm font-mono text-slate-900"
              />
            </div>
            <div>
              <label for="user-name" class="block text-sm font-medium text-slate-700 mb-1">显示名称</label>
              <input
                id="user-name"
                v-model="form.name"
                type="text"
                placeholder="例如 Alice"
                class="w-full rounded-lg border border-slate-200 bg-white px-3 py-2 text-sm text-slate-900"
              />
            </div>
            <div class="grid grid-cols-2 gap-3">
              <div>
                <label for="user-role" class="block text-sm font-medium text-slate-700 mb-1">角色</label>
                <select
                  id="user-role"
                  v-model="form.role"
                  class="w-full rounded-lg border border-slate-200 bg-white px-3 py-2 text-sm text-slate-900"
                >
                  <option value="user">普通用户</option>
                  <option value="admin">管理员</option>
                </select>
              </div>
              <div>
                <label for="user-limit" class="block text-sm font-medium text-slate-700 mb-1">日 Token 限额</label>
                <input
                  id="user-limit"
                  v-model.number="form.daily_token_limit"
                  type="number"
                  min="0"
                  class="w-full rounded-lg border border-slate-200 bg-white px-3 py-2 text-sm font-mono text-slate-900"
                />
              </div>
            </div>
          </div>
          <div class="flex justify-end gap-2 pt-2">
            <UiButton variant="secondary" size="sm" @click="showCreate = false">取消</UiButton>
            <UiButton type="submit" variant="primary" size="sm">创建用户</UiButton>
          </div>
        </form>
      </div>
    </main>
  </div>
</template>
