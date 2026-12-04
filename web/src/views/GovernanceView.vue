<script setup lang="ts">
import { ref, computed, onMounted } from 'vue';
import NavBar from '../components/NavBar.vue';
import GovernanceSkeleton from '../components/GovernanceSkeleton.vue';
import Icons from '../components/ui/Icons.vue';
import UiButton from '../components/ui/UiButton.vue';
import UiTooltip from '../components/ui/UiTooltip.vue';
import { useAdminConfig } from '../composables/useAdminConfig';
import { useToastStore } from '../stores/toast';
import type { ModelTestView } from '../types/admin';

const admin = useAdminConfig();
const toast = useToastStore();

const activeTab = ref<'providers' | 'models'>('providers');
const expandedProviders = ref<Record<string, boolean>>({});
const testingModel = ref<string | null>(null);
const testingKey = ref<string | null>(null);
const modelTestResults = ref<Record<string, ModelTestView>>({});

// Add Model Modal state
const showAddModel = ref(false);
const newModel = ref({
  provider: 'deepseek',
  name: '',
  display_name: '',
  tier: 'balanced',
  context_window: '128k',
  protocol: 'openai_chat',
  priority: 10,
});

// Add Key Modal state
const showAddKey = ref(false);
const newKey = ref({
  provider: 'deepseek',
  id: '',
  api_key: '',
  priority: 1,
  weight: 10,
});

const modelsByProvider = computed(() => {
  const map: Record<string, typeof admin.models.value> = {};
  for (const m of admin.models.value) {
    if (!map[m.provider]) map[m.provider] = [];
    map[m.provider].push(m);
  }
  return map;
});

const keysByProvider = computed(() => {
  const map: Record<string, typeof admin.keys.value> = {};
  for (const k of admin.keys.value) {
    if (!map[k.provider]) map[k.provider] = [];
    map[k.provider].push(k);
  }
  return map;
});

function toggleProvider(name: string) {
  expandedProviders.value[name] = !(expandedProviders.value[name] ?? true);
}

function formatStrategy(strategy?: string | null): string {
  const key = (strategy || '').toLowerCase();
  const map: Record<string, string> = {
    sticky_priority: '粘性优先',
    weighted: '权重调度',
    priority: '优先级调度',
    round_robin: '轮询调度',
    failover: '故障转移',
    least_used: '最少使用',
    random: '随机调度',
  };
  return map[key] || strategy || '默认调度';
}

function formatTier(tier?: string | null): string {
  const key = (tier || '').toLowerCase();
  if (key === 'flagship' || key === 'large') return '旗舰';
  if (key === 'fast' || key === 'light') return '轻量';
  if (key === 'balanced' || key === 'standard' || key === 'smart') return '主力';
  return tier || '主力';
}

function tierCategory(tier?: string | null): 'flagship' | 'fast' | 'balanced' {
  const key = (tier || '').toLowerCase();
  if (key === 'flagship' || key === 'large') return 'flagship';
  if (key === 'fast' || key === 'light') return 'fast';
  return 'balanced';
}

function formatProtocol(protocol?: string | null): string {
  const key = (protocol || '').toLowerCase();
  const map: Record<string, string> = {
    openai_chat: 'OpenAI 对话',
    openai_responses: 'OpenAI 响应',
    anthropic: 'Anthropic 协议',
    anthropic_messages: 'Anthropic 协议',
    gemini: 'Gemini 协议',
    antigravity: 'Antigravity 协议',
    auto: '自动识别',
  };
  return map[key] || protocol || 'OpenAI 对话';
}

function formatThinking(level?: string | null): string {
  const key = (level || '').toLowerCase();
  const map: Record<string, string> = {
    off: '关闭',
    none: '关闭',
    low: '低',
    medium: '中',
    high: '高',
    auto: '自动',
  };
  return map[key] || level || '关闭';
}

async function handleTestModel(modelName: string) {
  testingModel.value = modelName;
  try {
    const res = await admin.testModel(modelName);
    if (res) {
      modelTestResults.value = { ...modelTestResults.value, [modelName]: res };
      if (res.success) {
        toast.success(`${modelName} 连通测试通过 (${res.latency_ms}ms)`);
      } else {
        toast.error(`${modelName} 测试失败: ${res.message}`);
      }
    }
  } catch {
    toast.error(`测试模型 ${modelName} 失败`);
  } finally {
    testingModel.value = null;
  }
}

async function handleTestKey(keyId: string) {
  testingKey.value = keyId;
  try {
    const res = await admin.testKey(keyId);
    if (res?.success) {
      toast.success(`密钥 ${keyId} 探活成功 (${res.latency_ms}ms)`);
    } else {
      toast.warning(`密钥 ${keyId} 探活异常: ${res?.message ?? '未知错误'}`);
    }
  } finally {
    testingKey.value = null;
  }
}

async function submitAddModel() {
  if (!newModel.value.name.trim()) {
    toast.warning('请填写模型名称');
    return;
  }
  try {
    await admin.createModel({
      ...newModel.value,
      name: newModel.value.name.trim(),
      display_name: newModel.value.display_name.trim() || newModel.value.name.trim(),
      thinking_default: 'off',
      thinking_max: 'high',
    });
    showAddModel.value = false;
    newModel.value.name = '';
    newModel.value.display_name = '';
    toast.success('已新增模型路由配置');
  } catch (e) {
    toast.error(e instanceof Error ? e.message : '新增模型失败');
  }
}

async function handleDeleteModel(name: string) {
  const ok = await toast.confirm({
    title: '删除模型路由',
    message: `确认从网关配置中移除模型 "${name}"？已有请求将无法继续路由至此模型。`,
    confirmLabel: '确认删除',
    danger: true,
  });
  if (!ok) return;
  try {
    await admin.deleteModel(name);
    toast.success(`已删除模型 ${name}`);
  } catch (e) {
    toast.error(e instanceof Error ? e.message : '删除模型失败');
  }
}

async function submitAddKey() {
  if (!newKey.value.id.trim() || !newKey.value.api_key.trim()) {
    toast.warning('请填写密钥标识与凭证内容');
    return;
  }
  try {
    await admin.createKey({
      provider: newKey.value.provider,
      id: newKey.value.id.trim(),
      api_key: newKey.value.api_key.trim(),
      priority: newKey.value.priority,
      weight: newKey.value.weight,
    });
    showAddKey.value = false;
    newKey.value.id = '';
    newKey.value.api_key = '';
    toast.success('已添加上游密钥');
  } catch (e) {
    toast.error(e instanceof Error ? e.message : '新增密钥失败');
  }
}

async function handleDeleteKey(id: string) {
  const ok = await toast.confirm({
    title: '删除上游密钥',
    message: `确认永久移除密钥 "${id}"？`,
    confirmLabel: '确认删除',
    danger: true,
  });
  if (!ok) return;
  try {
    await admin.deleteKey(id);
    toast.success(`已删除密钥 ${id}`);
  } catch (e) {
    toast.error(e instanceof Error ? e.message : '删除密钥失败');
  }
}

onMounted(async () => {
  await admin.loadAll();
  for (const p of admin.providers.value) {
    expandedProviders.value[p.name] = true;
  }
  if (admin.providers.value.length > 0) {
    newModel.value.provider = admin.providers.value[0].name;
    newKey.value.provider = admin.providers.value[0].name;
  }
});
</script>

<template>
  <div class="min-h-screen flex flex-col">
    <NavBar />

    <main class="max-w-7xl w-full mx-auto px-4 sm:px-6 lg:px-8 py-6 flex-1">
      <div class="flex flex-wrap items-center justify-between gap-3 mb-5">
        <div>
          <h1 class="text-xl font-bold text-slate-900 tracking-tight">模型与服务商治理</h1>
          <p class="text-sm text-slate-500 mt-0.5">统一管理上游 Provider、模型路由优先级、降级链与凭证池状态</p>
        </div>
        <div class="flex items-center gap-2">
          <UiButton variant="secondary" size="sm" @click="showAddKey = true">
            <Icons name="key" size="14" />
            <span>新增密钥</span>
          </UiButton>
          <UiButton variant="primary" size="sm" @click="showAddModel = true">
            <Icons name="plus" size="14" />
            <span>新增模型</span>
          </UiButton>
        </div>
      </div>

      <GovernanceSkeleton v-if="admin.loading.value && admin.providers.value.length === 0" />

      <template v-else>
        <!-- Category Tabs -->
        <div class="flex items-center gap-6 border-b border-slate-900/10 mb-5">
          <button
            type="button"
            class="pb-2.5 -mb-px text-sm transition-colors cursor-pointer whitespace-nowrap border-b-2"
            :class="activeTab === 'providers' ? 'border-slate-900 text-slate-900 font-semibold' : 'border-transparent text-slate-500 hover:text-slate-900 font-medium'"
            @click="activeTab = 'providers'"
          >
            按服务商分组 <span class="font-mono text-xs text-slate-400 ml-1">{{ admin.providers.value.length }}</span>
          </button>
          <button
            type="button"
            class="pb-2.5 -mb-px text-sm transition-colors cursor-pointer whitespace-nowrap border-b-2"
            :class="activeTab === 'models' ? 'border-slate-900 text-slate-900 font-semibold' : 'border-transparent text-slate-500 hover:text-slate-900 font-medium'"
            @click="activeTab = 'models'"
          >
            全部模型清单 <span class="font-mono text-xs text-slate-400 ml-1">{{ admin.models.value.length }}</span>
          </button>
        </div>

        <!-- Grouped by Provider -->
        <div v-if="activeTab === 'providers'" class="space-y-4">
          <section
            v-for="provider in admin.providers.value"
            :key="provider.name"
            class="swiss-card overflow-hidden"
          >
            <div
              class="px-5 py-4 flex flex-wrap items-center justify-between gap-3 cursor-pointer hover:bg-white/35 transition-colors"
              @click="toggleProvider(provider.name)"
            >
              <div class="flex items-center gap-3 min-w-0">
                <div class="w-10 h-10 rounded-xl bg-slate-900 text-white flex items-center justify-center font-bold text-xs tracking-wider uppercase shrink-0">
                  {{ provider.name.slice(0, 2) }}
                </div>
                <div class="min-w-0">
                  <div class="flex items-center gap-2 flex-wrap">
                    <h2 class="text-base font-bold text-slate-900 tracking-tight">{{ provider.name }}</h2>
                    <span class="px-2 py-0.5 text-xs font-medium rounded-md bg-slate-900/[0.06] text-slate-700">
                      {{ formatProtocol(provider.default_protocol) }}
                    </span>
                    <span class="px-2 py-0.5 text-xs font-medium rounded-md bg-teal-600/10 text-teal-800">
                      {{ formatStrategy(provider.strategy) }}
                    </span>
                  </div>
                  <div class="text-xs font-mono text-slate-400 truncate mt-0.5">
                    {{ provider.base_url }}
                  </div>
                </div>
              </div>

              <div class="flex items-center gap-3 shrink-0">
                <span class="text-xs text-slate-600 tabular-nums">
                  {{ (modelsByProvider[provider.name] ?? []).length }} 模型 · {{ (keysByProvider[provider.name] ?? []).length }} 密钥
                </span>
                <Icons
                  :name="expandedProviders[provider.name] !== false ? 'chevron-down' : 'chevron-right'"
                  size="16"
                  class="text-slate-400"
                />
              </div>
            </div>

            <div
              v-if="expandedProviders[provider.name] !== false"
              class="px-5 pb-5 pt-2 border-t border-slate-200/60 space-y-4"
            >
              <!-- Models List -->
              <div>
                <h3 class="text-xs font-semibold uppercase tracking-wider text-slate-500 mb-2">模型路由</h3>
                <div class="divide-y divide-slate-200/40">
                  <div
                    v-for="model in modelsByProvider[provider.name] ?? []"
                    :key="`${model.provider}:${model.name}`"
                    class="py-2.5 px-2.5 -mx-2.5 rounded-lg hover:bg-white/40 transition-colors flex flex-wrap items-center justify-between gap-2"
                  >
                    <div class="flex items-center gap-2 flex-wrap min-w-0">
                      <span class="text-sm font-semibold text-slate-900">{{ model.name }}</span>
                      <span class="px-1.5 py-0.5 rounded-md bg-slate-900/[0.06] text-[11px] font-mono text-slate-600 tabular-nums">
                        {{ model.context_window }}
                      </span>
                      <span
                        class="px-1.5 py-0.5 rounded-md text-[11px] font-medium"
                        :class="{
                          'bg-amber-500/12 text-amber-800': tierCategory(model.tier) === 'flagship',
                          'bg-sky-500/12 text-sky-800': tierCategory(model.tier) === 'fast',
                          'bg-slate-900/[0.06] text-slate-700': tierCategory(model.tier) === 'balanced',
                        }"
                      >
                        {{ formatTier(model.tier) }}
                      </span>
                      <span v-if="model.priority != null" class="text-xs font-mono text-slate-500 tabular-nums">
                        P{{ model.priority }}
                      </span>
                    </div>

                    <div class="flex items-center gap-2">
                      <span
                        v-if="modelTestResults[model.name]"
                        class="text-xs font-mono font-medium tabular-nums px-2 py-0.5 rounded-md"
                        :class="modelTestResults[model.name].success ? 'bg-emerald-500/12 text-emerald-800' : 'bg-rose-500/12 text-rose-700'"
                      >
                        {{ modelTestResults[model.name].success ? `${modelTestResults[model.name].latency_ms}ms` : '失败' }}
                      </span>
                      <UiTooltip content="发起连通性与首字延迟拨测">
                        <UiButton
                          variant="ghost"
                          size="sm"
                          :disabled="testingModel === model.name"
                          :aria-label="`测试模型 ${model.name}`"
                          @click="handleTestModel(model.name)"
                        >
                          <Icons name="play" size="13" />
                          <span>测试</span>
                        </UiButton>
                      </UiTooltip>
                      <UiTooltip content="删除此模型路由">
                        <UiButton
                          variant="ghost"
                          size="sm"
                          class="text-slate-400 hover:text-rose-600"
                          :aria-label="`删除模型 ${model.name}`"
                          @click="handleDeleteModel(model.name)"
                        >
                          <Icons name="trash" size="13" />
                        </UiButton>
                      </UiTooltip>
                    </div>
                  </div>
                </div>
              </div>

              <!-- Keys List -->
              <div>
                <h3 class="text-xs font-semibold uppercase tracking-wider text-slate-500 mb-2">密钥池</h3>
                <div class="divide-y divide-slate-200/40">
                  <div
                    v-for="k in keysByProvider[provider.name] ?? []"
                    :key="k.id"
                    class="py-2 px-2.5 -mx-2.5 rounded-lg hover:bg-white/40 transition-colors flex flex-wrap items-center justify-between gap-2"
                  >
                    <div class="flex items-center gap-2.5 flex-wrap min-w-0">
                      <span
                        class="w-1.5 h-1.5 rounded-full shrink-0"
                        :class="{
                          'bg-emerald-500': k.state === 'active',
                          'bg-amber-500': k.state === 'cooling_down',
                          'bg-rose-500': k.state === 'disabled',
                        }"
                      />
                      <span class="font-mono text-[13px] font-medium text-slate-800">{{ k.id }}</span>
                      <span class="font-mono text-xs text-slate-400">{{ k.masked_key }}</span>
                      <span
                        v-if="k.state !== 'active'"
                        class="px-2 py-0.5 rounded-md text-[11px] font-medium"
                        :class="{
                          'bg-amber-500/12 text-amber-800': k.state === 'cooling_down',
                          'bg-rose-500/12 text-rose-700': k.state === 'disabled',
                        }"
                      >
                        {{ k.state === 'cooling_down' ? '冷却中' : '已禁用' }}
                      </span>
                    </div>

                    <div class="flex items-center gap-2">
                      <UiButton
                        variant="ghost"
                        size="sm"
                        :disabled="testingKey === k.id"
                        :aria-label="`测试密钥 ${k.id}`"
                        @click="handleTestKey(k.id)"
                      >
                        <Icons name="refresh" size="13" :class="testingKey === k.id ? 'animate-spin' : ''" />
                        <span>探活</span>
                      </UiButton>
                      <UiButton
                        variant="ghost"
                        size="sm"
                        class="text-slate-400 hover:text-rose-600"
                        :aria-label="`删除密钥 ${k.id}`"
                        @click="handleDeleteKey(k.id)"
                      >
                        <Icons name="trash" size="13" />
                      </UiButton>
                    </div>
                  </div>
                </div>
              </div>
            </div>
          </section>
        </div>

        <!-- Flat Models List -->
        <div v-else class="swiss-card p-5 overflow-x-auto">
          <table class="w-full text-left border-collapse">
            <thead>
              <tr class="text-xs text-slate-500 border-b border-slate-200/70">
                <th class="py-2.5 pr-4 font-semibold">模型标识</th>
                <th class="py-2.5 px-3 font-semibold">服务商</th>
                <th class="py-2.5 px-3 font-semibold">协议</th>
                <th class="py-2.5 px-3 font-semibold">上下文</th>
                <th class="py-2.5 px-3 font-semibold">思考模式</th>
                <th class="py-2.5 pl-3 font-semibold text-right">操作</th>
              </tr>
            </thead>
            <tbody class="divide-y divide-slate-200/50 text-sm">
              <tr v-for="m in admin.models.value" :key="`${m.provider}-${m.name}`" class="hover:bg-white/40">
                <td class="py-3 pr-4 font-semibold text-slate-900">{{ m.name }}</td>
                <td class="py-3 px-3 text-xs text-slate-600">{{ m.provider }}</td>
                <td class="py-3 px-3 text-xs text-slate-600">{{ formatProtocol(m.protocol || 'auto') }}</td>
                <td class="py-3 px-3 font-mono text-xs text-slate-600">{{ m.context_window }}</td>
                <td class="py-3 px-3 text-xs text-slate-600">{{ formatThinking(m.thinking_default) }} / {{ formatThinking(m.thinking_max) }}</td>
                <td class="py-3 pl-3 text-right">
                  <UiButton variant="ghost" size="sm" @click="handleTestModel(m.name)">测试</UiButton>
                  <UiButton variant="ghost" size="sm" class="text-rose-600" @click="handleDeleteModel(m.name)">删除</UiButton>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
      </template>

      <!-- Add Model Modal -->
      <div
        v-if="showAddModel"
        class="fixed inset-0 z-50 bg-slate-900/35 backdrop-blur-xs flex items-center justify-center p-4"
        @click="showAddModel = false"
      >
        <form
          class="bg-white/95 backdrop-blur-xl rounded-2xl border border-slate-200 shadow-2xl max-w-md w-full p-6 space-y-4"
          @click.stop
          @submit.prevent="submitAddModel"
        >
          <h2 class="text-base font-bold text-slate-900">新增模型路由</h2>
          <div class="space-y-3">
            <div>
              <label for="model-provider" class="block text-sm font-medium text-slate-700 mb-1">所属服务商</label>
              <select
                id="model-provider"
                v-model="newModel.provider"
                class="w-full rounded-lg border border-slate-200 bg-white px-3 py-2 text-sm text-slate-900"
              >
                <option v-for="p in admin.providers.value" :key="p.name" :value="p.name">{{ p.name }}</option>
              </select>
            </div>
            <div>
              <label for="model-name" class="block text-sm font-medium text-slate-700 mb-1">模型名称 (Model ID)</label>
              <input
                id="model-name"
                v-model="newModel.name"
                type="text"
                placeholder="例如 gemini-2.5-pro"
                required
                class="w-full rounded-lg border border-slate-200 bg-white px-3 py-2 text-sm font-mono text-slate-900"
              />
            </div>
            <div class="grid grid-cols-2 gap-3">
              <div>
                <label for="model-tier" class="block text-sm font-medium text-slate-700 mb-1">等级</label>
                <select
                  id="model-tier"
                  v-model="newModel.tier"
                  class="w-full rounded-lg border border-slate-200 bg-white px-3 py-2 text-sm text-slate-900"
                >
                  <option value="flagship">旗舰</option>
                  <option value="balanced">主力</option>
                  <option value="fast">轻量</option>
                </select>
              </div>
              <div>
                <label for="model-ctx" class="block text-sm font-medium text-slate-700 mb-1">上下文窗口</label>
                <input
                  id="model-ctx"
                  v-model="newModel.context_window"
                  type="text"
                  class="w-full rounded-lg border border-slate-200 bg-white px-3 py-2 text-sm font-mono text-slate-900"
                />
              </div>
            </div>
          </div>
          <div class="flex justify-end gap-2 pt-2">
            <UiButton variant="secondary" size="sm" @click="showAddModel = false">取消</UiButton>
            <UiButton type="submit" variant="primary" size="sm">保存模型</UiButton>
          </div>
        </form>
      </div>

      <!-- Add Key Modal -->
      <div
        v-if="showAddKey"
        class="fixed inset-0 z-50 bg-slate-900/35 backdrop-blur-xs flex items-center justify-center p-4"
        @click="showAddKey = false"
      >
        <form
          class="bg-white/95 backdrop-blur-xl rounded-2xl border border-slate-200 shadow-2xl max-w-md w-full p-6 space-y-4"
          @click.stop
          @submit.prevent="submitAddKey"
        >
          <h2 class="text-base font-bold text-slate-900">新增上游密钥</h2>
          <div class="space-y-3">
            <div>
              <label for="key-provider" class="block text-sm font-medium text-slate-700 mb-1">所属服务商</label>
              <select
                id="key-provider"
                v-model="newKey.provider"
                class="w-full rounded-lg border border-slate-200 bg-white px-3 py-2 text-sm text-slate-900"
              >
                <option v-for="p in admin.providers.value" :key="p.name" :value="p.name">{{ p.name }}</option>
              </select>
            </div>
            <div>
              <label for="key-id" class="block text-sm font-medium text-slate-700 mb-1">密钥标识 (ID)</label>
              <input
                id="key-id"
                v-model="newKey.id"
                type="text"
                placeholder="例如 ds-prod-02"
                required
                class="w-full rounded-lg border border-slate-200 bg-white px-3 py-2 text-sm font-mono text-slate-900"
              />
            </div>
            <div>
              <label for="key-secret" class="block text-sm font-medium text-slate-700 mb-1">API Key / Token</label>
              <input
                id="key-secret"
                v-model="newKey.api_key"
                type="password"
                placeholder="sk-..."
                required
                class="w-full rounded-lg border border-slate-200 bg-white px-3 py-2 text-sm font-mono text-slate-900"
              />
            </div>
          </div>
          <div class="flex justify-end gap-2 pt-2">
            <UiButton variant="secondary" size="sm" @click="showAddKey = false">取消</UiButton>
            <UiButton type="submit" variant="primary" size="sm">添加密钥</UiButton>
          </div>
        </form>
      </div>
    </main>
  </div>
</template>
