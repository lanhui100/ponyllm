<script setup lang="ts">
import { ref, onMounted } from 'vue';
import NavBar from '../components/NavBar.vue';
import Icons from '../components/ui/Icons.vue';
import UiButton from '../components/ui/UiButton.vue';
import { useToastStore } from '../stores/toast';
import { formatDateTime, formatTokenHuman } from '../utils/format';
import type { GatewayKeyView } from '../types/admin';

const toast = useToastStore();

const tokens = ref<GatewayKeyView[]>([]);
const loading = ref(true);
const showCreate = ref(false);
const newlyIssuedSecret = ref<string | null>(null);

const form = ref({
  name: '',
  scope: 'inference',
  models: '',
});

async function loadTokens() {
  loading.value = true;
  try {
    const res = await fetch('/api/admin/gateway-keys', { credentials: 'include' });
    if (res.ok) tokens.value = await res.json();
  } finally {
    loading.value = false;
  }
}

async function createToken() {
  if (!form.value.name.trim()) {
    toast.warning('请填写 Token 名称');
    return;
  }
  const models = form.value.models
    .split(',')
    .map((s) => s.trim())
    .filter(Boolean);

  const res = await fetch('/api/admin/gateway-keys', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    credentials: 'include',
    body: JSON.stringify({
      name: form.value.name.trim(),
      scope: form.value.scope,
      models: models.length > 0 ? models : undefined,
    }),
  });
  if (!res.ok) {
    toast.error('签发 Token 失败');
    return;
  }
  const data = await res.json();
  newlyIssuedSecret.value = data.secret || null;
  showCreate.value = false;
  form.value.name = '';
  form.value.models = '';
  await loadTokens();
  toast.success('已签发新的网关访问 Token');
}

async function revokeToken(item: GatewayKeyView) {
  const ok = await toast.confirm({
    title: '吊销访问 Token',
    message: `确认吊销 "${item.name}" (${item.prefix}...)？吊销后立即失效且不可恢复。`,
    confirmLabel: '确认吊销',
    danger: true,
  });
  if (!ok) return;
  const res = await fetch(`/api/admin/gateway-keys/${encodeURIComponent(item.id)}/revoke`, {
    method: 'POST',
    credentials: 'include',
  });
  if (res.ok) {
    await loadTokens();
    toast.success(`已吊销 ${item.name}`);
  } else {
    toast.error('吊销失败');
  }
}

async function copySecret() {
  if (!newlyIssuedSecret.value) return;
  try {
    await navigator.clipboard.writeText(newlyIssuedSecret.value);
    toast.success('已复制明文 Token 到剪贴板');
  } catch {
    toast.info('请手动选中复制');
  }
}

function formatScope(scope: string): string {
  const map: Record<string, string> = {
    inference: '模型推理',
    readonly: '只读权限',
    admin: '完全管理',
  };
  return map[scope] || scope;
}

onMounted(loadTokens);
</script>

<template>
  <div class="min-h-screen flex flex-col">
    <NavBar />

    <main class="max-w-7xl w-full mx-auto px-4 sm:px-6 lg:px-8 py-6 flex-1">
      <div class="flex flex-wrap items-center justify-between gap-3 mb-5">
        <div>
          <h1 class="text-xl font-bold text-slate-900 tracking-tight">我的网关 Token</h1>
          <p class="text-sm text-slate-500 mt-0.5">签发按权限域与模型白名单隔离的 API Key，用于 OpenAI / Anthropic / Gemini 客户端接入</p>
        </div>
        <UiButton variant="primary" size="sm" @click="showCreate = true">
          <Icons name="plus" size="14" />
          <span>创建 Token</span>
        </UiButton>
      </div>

      <!-- Newly issued one-time secret banner -->
      <div
        v-if="newlyIssuedSecret"
        class="mb-5 p-4 rounded-xl bg-emerald-50/90 border border-emerald-200 flex flex-wrap items-center justify-between gap-3"
      >
        <div class="min-w-0">
          <div class="text-sm font-semibold text-emerald-900">新 Token 已生成（仅展示一次，请妥善保存）</div>
          <code class="block mt-1 font-mono text-xs bg-white px-3 py-1.5 rounded-lg border border-emerald-200 text-slate-900 break-all">
            {{ newlyIssuedSecret }}
          </code>
        </div>
        <div class="flex items-center gap-2 shrink-0">
          <UiButton variant="secondary" size="sm" @click="copySecret">
            <Icons name="copy" size="13" />
            <span>复制</span>
          </UiButton>
          <UiButton variant="ghost" size="sm" @click="newlyIssuedSecret = null">关闭</UiButton>
        </div>
      </div>

      <div class="swiss-card overflow-hidden">
        <div class="overflow-x-auto">
          <table class="w-full text-left border-collapse">
            <thead>
              <tr class="text-xs text-slate-500 border-b border-slate-200/70 bg-white/40">
                <th class="py-3 pl-5 pr-3 font-semibold">名称 / 前缀</th>
                <th class="py-3 px-3 font-semibold">权限域</th>
                <th class="py-3 px-3 font-semibold">允许模型</th>
                <th class="py-3 px-3 font-semibold text-right">调用 / Token 用量</th>
                <th class="py-3 px-3 font-semibold">创建时间</th>
                <th class="py-3 pr-5 pl-3 font-semibold text-right">操作</th>
              </tr>
            </thead>
            <tbody class="divide-y divide-slate-200/50 text-sm">
              <tr v-for="t in tokens" :key="t.id" class="hover:bg-white/50">
                <td class="py-3 pl-5 pr-3">
                  <div class="font-semibold text-slate-900 flex items-center gap-2">
                    <span>{{ t.name }}</span>
                    <span
                      v-if="t.revoked"
                      class="px-1.5 py-0.5 text-[11px] rounded-md bg-rose-500/12 text-rose-700 font-medium"
                    >
                      已吊销
                    </span>
                  </div>
                  <div class="font-mono text-xs text-slate-400">{{ t.prefix }}...</div>
                </td>
                <td class="py-3 px-3">
                  <span class="px-2 py-0.5 rounded-md text-xs font-medium bg-slate-900/[0.06] text-slate-700">
                    {{ formatScope(t.scope) }}
                  </span>
                </td>
                <td class="py-3 px-3 text-xs text-slate-600">
                  <span v-if="t.models && t.models.length > 0" class="font-mono">{{ t.models.join(', ') }}</span>
                  <span v-else>全部可用模型</span>
                </td>
                <td class="py-3 px-3 text-right text-xs tabular-nums text-slate-700 whitespace-nowrap">
                  <span class="font-mono">{{ t.requests_used.toLocaleString() }}</span> 次 · <span class="font-mono">{{ formatTokenHuman(t.tokens_used) }}</span>
                </td>
                <td class="py-3 px-3 font-mono text-xs text-slate-500">
                  {{ formatDateTime(t.created_at) }}
                </td>
                <td class="py-3 pr-5 pl-3 text-right">
                  <UiButton
                    v-if="!t.revoked"
                    variant="ghost"
                    size="sm"
                    class="text-rose-600 hover:bg-rose-50"
                    @click="revokeToken(t)"
                  >
                    吊销
                  </UiButton>
                  <span v-else class="text-xs text-slate-400">--</span>
                </td>
              </tr>
              <tr v-if="!loading && tokens.length === 0">
                <td colspan="6" class="py-10 text-center text-sm text-slate-400">暂无已签发的 Token</td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>

      <!-- Create Token Modal -->
      <div
        v-if="showCreate"
        class="fixed inset-0 z-50 bg-slate-900/35 backdrop-blur-xs flex items-center justify-center p-4"
        @click="showCreate = false"
      >
        <form
          class="bg-white/95 backdrop-blur-xl rounded-2xl border border-slate-200 shadow-2xl max-w-md w-full p-6 space-y-4"
          @click.stop
          @submit.prevent="createToken"
        >
          <h2 class="text-base font-bold text-slate-900">签发新 Token</h2>
          <div class="space-y-3">
            <div>
              <label for="token-name" class="block text-sm font-medium text-slate-700 mb-1">Token 名称</label>
              <input
                id="token-name"
                v-model="form.name"
                type="text"
                placeholder="例如 Claude Code 本地开发环境"
                required
                class="w-full rounded-lg border border-slate-200 bg-white px-3 py-2 text-sm text-slate-900"
              />
            </div>
            <div>
              <label for="token-scope" class="block text-sm font-medium text-slate-700 mb-1">权限域 (Scope)</label>
              <select
                id="token-scope"
                v-model="form.scope"
                class="w-full rounded-lg border border-slate-200 bg-white px-3 py-2 text-sm text-slate-900"
              >
                <option value="inference">模型推理（仅调用模型）</option>
                <option value="readonly">只读权限（仅查看遥测与模型列表）</option>
                <option value="admin">完全管理（全部管理权限）</option>
              </select>
            </div>
            <div>
              <label for="token-models" class="block text-sm font-medium text-slate-700 mb-1">允许模型白名单 (可选，逗号分隔)</label>
              <input
                id="token-models"
                v-model="form.models"
                type="text"
                placeholder="留空表示不限制，例如 gemini-2.5-flash, deepseek-chat"
                class="w-full rounded-lg border border-slate-200 bg-white px-3 py-2 text-sm font-mono text-slate-900"
              />
            </div>
          </div>
          <div class="flex justify-end gap-2 pt-2">
            <UiButton variant="secondary" size="sm" @click="showCreate = false">取消</UiButton>
            <UiButton type="submit" variant="primary" size="sm">签发</UiButton>
          </div>
        </form>
      </div>
    </main>
  </div>
</template>
