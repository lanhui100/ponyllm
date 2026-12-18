<script setup lang="ts">
import { computed, onMounted, ref } from 'vue';
import { useAdminPlugins } from '../../composables/useAdminPlugins';
import { isUnauthorized } from '../../lib/alova';
import type { AdminPluginView, PluginCapability, PluginHealthStatus } from '../../types/admin';
import Icons from '../ui/Icons.vue';
import UiButton from '../ui/UiButton.vue';
import UiCollapsible from '../ui/UiCollapsible.vue';
import PluginSchemaForm from './PluginSchemaForm.vue';

const props = defineProps<{
  adminWriteEnabled: boolean;
}>();

const emit = defineEmits<{
  (e: 'notice', message: string): void;
}>();

const {
  plugins,
  loading,
  error,
  registering,
  probingIds,
  togglingIds,
  deletingIds,
  fetchPlugins,
  registerExternalPlugin,
  togglePluginEnabled,
  unregisterExternalPlugin,
  probeHealth,
} = useAdminPlugins();

const showRegisterForm = ref(false);
const sidecarEndpoint = ref('');
const sidecarSecret = ref('');
const formError = ref<string | null>(null);
const expandedSchemaIds = ref<Set<string>>(new Set());
const confirmingDeleteId = ref<string | null>(null);

const builtinCount = computed(
  () => plugins.value.filter((p) => p.manifest.kind === 'builtin').length,
);
const externalCount = computed(
  () => plugins.value.filter((p) => p.manifest.kind === 'external_sidecar').length,
);

const CAPABILITY_LABELS: Record<PluginCapability, string> = {
  auth: '鉴权',
  quota_probe: '配额探针',
  egress_proxy: '出口代理',
  data_plane_invoke: '数据面推理',
  model_catalog: '模型目录',
  error_classifier: '错误分类',
};

function capabilityLabel(cap: PluginCapability): string {
  return Object.prototype.hasOwnProperty.call(CAPABILITY_LABELS, cap)
    ? CAPABILITY_LABELS[cap]
    : String(cap);
}

function hasControlOrWhitespace(raw: string): boolean {
  for (let i = 0; i < raw.length; i += 1) {
    const code = raw.charCodeAt(i);
    if (code <= 0x20 || code === 0x7f) {
      return true;
    }
  }
  return false;
}

function isValidSidecarEndpoint(raw: string): boolean {
  const trimmed = raw.trim();
  if (!trimmed || hasControlOrWhitespace(trimmed)) {
    return false;
  }
  try {
    const parsed = new URL(trimmed);
    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
      return false;
    }
    if (!parsed.hostname) {
      return false;
    }
    if (parsed.username || parsed.password || parsed.search || parsed.hash) {
      return false;
    }
    return true;
  } catch {
    return false;
  }
}

function healthBadgeMeta(plugin: AdminPluginView): { label: string; cls: string; dot: string } {
  if (!plugin.enabled) {
    return { label: '已禁用', cls: 'bg-slate-100 text-slate-500', dot: 'bg-slate-400' };
  }
  const status: PluginHealthStatus | undefined = plugin.health?.status;
  if (status === 'healthy') {
    const lat = typeof plugin.health?.latency_ms === 'number' ? ` · ${plugin.health.latency_ms}ms` : '';
    return { label: `健康${lat}`, cls: 'bg-emerald-50 text-emerald-700', dot: 'bg-emerald-500' };
  }
  if (status === 'degraded') {
    return { label: '降级', cls: 'bg-amber-50 text-amber-700', dot: 'bg-amber-500' };
  }
  if (status === 'unhealthy') {
    return { label: '异常', cls: 'bg-rose-50 text-rose-700', dot: 'bg-rose-500' };
  }
  return { label: '已启用', cls: 'bg-teal-50 text-teal-700', dot: 'bg-teal-500' };
}

function toggleSchemaPreview(id: string) {
  const next = new Set(expandedSchemaIds.value);
  if (next.has(id)) {
    next.delete(id);
  } else {
    next.add(id);
  }
  expandedSchemaIds.value = next;
}

function resetRegisterForm() {
  sidecarEndpoint.value = '';
  sidecarSecret.value = '';
  formError.value = null;
}

function toggleRegisterForm() {
  if (showRegisterForm.value) {
    resetRegisterForm();
    showRegisterForm.value = false;
  } else {
    showRegisterForm.value = true;
  }
}

async function handleRegisterSidecar() {
  if (!props.adminWriteEnabled) return;
  formError.value = null;
  const endpoint = sidecarEndpoint.value.trim();
  if (!isValidSidecarEndpoint(endpoint)) {
    formError.value =
      '请输入合法的 Sidecar 端点（仅支持无凭据、无查询参数的 http:// 或 https://，如 http://127.0.0.1:9101）';
    return;
  }
  try {
    const secret = sidecarSecret.value.trim();
    const created = await registerExternalPlugin({
      endpoint,
      shared_secret: secret.length > 0 ? secret : undefined,
    });
    resetRegisterForm();
    showRegisterForm.value = false;
    emit('notice', `已注册外部插件 ${created.manifest.display_name}`);
  } catch (err) {
    if (isUnauthorized(err)) return;
    formError.value = err instanceof Error ? err.message : '注册外部插件失败';
  }
}

async function handleToggle(plugin: AdminPluginView) {
  if (!props.adminWriteEnabled) return;
  try {
    const updated = await togglePluginEnabled(plugin.manifest.id, !plugin.enabled);
    emit(
      'notice',
      `${updated.manifest.display_name} 已${updated.enabled ? '启用' : '禁用'}`,
    );
  } catch (err) {
    if (isUnauthorized(err)) return;
    emit('notice', err instanceof Error ? err.message : '切换插件状态失败');
  }
}

async function handleProbe(plugin: AdminPluginView) {
  if (!props.adminWriteEnabled) return;
  try {
    const health = await probeHealth(plugin.manifest.id);
    const suffix = typeof health.latency_ms === 'number' ? ` (${health.latency_ms}ms)` : '';
    emit('notice', `${plugin.manifest.display_name} 健康状态：${health.status}${suffix}`);
  } catch (err) {
    if (isUnauthorized(err)) return;
    emit('notice', err instanceof Error ? err.message : '插件健康探测失败');
  }
}

async function handleConfirmDelete(plugin: AdminPluginView) {
  if (!props.adminWriteEnabled) return;
  const targetId = plugin.manifest.id;
  try {
    await unregisterExternalPlugin(targetId);
    if (confirmingDeleteId.value === targetId) {
      confirmingDeleteId.value = null;
    }
    if (expandedSchemaIds.value.has(targetId)) {
      const next = new Set(expandedSchemaIds.value);
      next.delete(targetId);
      expandedSchemaIds.value = next;
    }
    emit('notice', `已注销外部插件 ${plugin.manifest.display_name}`);
  } catch (err) {
    if (isUnauthorized(err)) return;
    emit('notice', err instanceof Error ? err.message : '注销外部插件失败');
  }
}

onMounted(() => {
  void fetchPlugins();
});
</script>

<template>
  <section class="space-y-4" data-testid="plugins-section">
    <!-- 顶部极简摘要与操作栏 -->
    <div class="swiss-card px-5 py-4 flex flex-wrap items-center justify-between gap-3">
      <div>
        <h2 class="text-base font-semibold text-slate-900">插件与扩展能力</h2>
        <p class="text-xs text-slate-500 mt-0.5">
          共 {{ plugins.length }} 个插件（内置 {{ builtinCount }} · 外部 Sidecar {{ externalCount }}），支持按热点分层动态渲染配置 Schema。
        </p>
      </div>
      <div class="flex items-center gap-2">
        <UiButton
          variant="ghost"
          size="sm"
          :disabled="loading"
          data-testid="plugins-refresh-btn"
          @click="fetchPlugins()"
        >
          <Icons name="refresh" size="14" :class="loading ? 'animate-spin' : ''" aria-hidden="true" />
          <span>刷新</span>
        </UiButton>
        <UiButton
          v-if="adminWriteEnabled"
          variant="default"
          size="sm"
          :aria-expanded="showRegisterForm"
          data-testid="plugins-register-toggle-btn"
          @click="toggleRegisterForm"
        >
          <Icons name="plus" size="14" aria-hidden="true" />
          <span>注册 Sidecar</span>
        </UiButton>
      </div>
    </div>

    <!-- 内联折叠注册外部 Sidecar 表单（严禁抽屉；仅写权限开启时挂载） -->
    <UiCollapsible v-if="adminWriteEnabled" :open="showRegisterForm">
      <form
        class="swiss-card px-5 py-4 space-y-3 border border-orange-200/70"
        data-testid="plugins-register-form"
        @submit.prevent="handleRegisterSidecar"
      >
        <div class="flex items-center justify-between">
          <div class="text-sm font-semibold text-slate-900">注册外部 Sidecar 插件</div>
          <span class="text-[11px] text-slate-500">仅允许本机环回 HTTP 或受信任 HTTPS 端点</span>
        </div>

        <div class="grid grid-cols-1 md:grid-cols-2 gap-3">
          <div class="space-y-1">
            <label for="sidecar-endpoint-input" class="text-xs font-medium text-slate-700">
              Sidecar 端点 URL <span class="text-orange-600" aria-hidden="true">*</span>
            </label>
            <input
              id="sidecar-endpoint-input"
              v-model="sidecarEndpoint"
              type="text"
              placeholder="http://127.0.0.1:9101"
              class="w-full px-3 py-1.5 text-xs font-mono bg-white/85 border border-slate-200 rounded-lg text-slate-800 focus:outline-none focus:border-orange-400"
              data-testid="sidecar-endpoint-input"
            />
          </div>

          <div class="space-y-1">
            <label for="sidecar-secret-input" class="text-xs font-medium text-slate-700">
              共享密钥 (可选 Bearer Token)
            </label>
            <input
              id="sidecar-secret-input"
              v-model="sidecarSecret"
              type="password"
              autocomplete="off"
              placeholder="留空则不附带鉴权头"
              class="w-full px-3 py-1.5 text-xs bg-white/85 border border-slate-200 rounded-lg text-slate-800 focus:outline-none focus:border-orange-400"
              data-testid="sidecar-secret-input"
            />
          </div>
        </div>

        <p v-if="formError" class="text-xs text-rose-600" role="alert" data-testid="sidecar-form-error">
          {{ formError }}
        </p>

        <div class="flex items-center justify-end gap-2 pt-1">
          <UiButton
            type="button"
            variant="ghost"
            size="sm"
            @click="() => { resetRegisterForm(); showRegisterForm = false; }"
          >
            取消
          </UiButton>
          <UiButton
            type="submit"
            variant="default"
            size="sm"
            :disabled="registering"
            data-testid="sidecar-submit-btn"
          >
            {{ registering ? '连接中…' : '验证并注册' }}
          </UiButton>
        </div>
      </form>
    </UiCollapsible>

    <!-- 错误提示 -->
    <div
      v-if="error"
      class="swiss-card px-5 py-4 border border-rose-200/80 bg-rose-50/50 text-xs text-rose-700 flex items-center justify-between"
      role="alert"
      data-testid="plugins-error"
    >
      <span>{{ error }}</span>
      <UiButton variant="ghost" size="sm" @click="fetchPlugins()">重试</UiButton>
    </div>

    <!-- 首次加载态 -->
    <div
      v-else-if="loading && plugins.length === 0"
      class="swiss-card px-5 py-10 text-center text-xs text-slate-500"
      data-testid="plugins-loading"
    >
      正在加载已注册插件…
    </div>

    <!-- 空状态 -->
    <div
      v-else-if="plugins.length === 0"
      class="swiss-card px-5 py-12 text-center"
      data-testid="plugins-empty"
    >
      <p class="text-sm font-medium text-slate-700">暂无已注册插件</p>
      <p class="text-xs text-slate-500 mt-1">后端启动时会自动加载内置插件，或通过上方注册外部 Sidecar。</p>
    </div>

    <!-- 插件卡片列表 -->
    <div v-else class="space-y-3" data-testid="plugins-list">
      <article
        v-for="plugin in plugins"
        :key="plugin.manifest.id"
        class="swiss-card px-5 py-4 space-y-3"
        :data-testid="`plugin-card-${plugin.manifest.id}`"
      >
        <div class="flex flex-wrap items-start justify-between gap-3">
          <div class="space-y-1 min-w-0">
            <div class="flex flex-wrap items-center gap-2">
              <h3 class="text-sm font-semibold text-slate-900">{{ plugin.manifest.display_name }}</h3>
              <span class="font-mono text-[11px] text-slate-400">{{ plugin.manifest.id }}</span>
              <span class="font-mono text-[11px] text-slate-400">v{{ plugin.manifest.version }}</span>
              <span
                class="px-2 py-0.5 rounded-full text-[11px] font-medium"
                :class="plugin.manifest.kind === 'external_sidecar' ? 'bg-orange-50 text-orange-700' : 'bg-slate-100 text-slate-600'"
              >
                {{ plugin.manifest.kind === 'external_sidecar' ? '外部 Sidecar' : '内置插件' }}
              </span>
              <span
                class="inline-flex items-center gap-1.5 px-2 py-0.5 rounded-full text-[11px] font-medium"
                :class="healthBadgeMeta(plugin).cls"
                :data-testid="`plugin-health-${plugin.manifest.id}`"
              >
                <span class="w-1.5 h-1.5 rounded-full" :class="healthBadgeMeta(plugin).dot" />
                {{ healthBadgeMeta(plugin).label }}
              </span>
            </div>

            <p v-if="plugin.manifest.description" class="text-xs text-slate-600 leading-relaxed">
              {{ plugin.manifest.description }}
            </p>

            <div class="flex flex-wrap items-center gap-1.5 pt-0.5">
              <span
                v-for="cap in plugin.manifest.capabilities"
                :key="cap"
                class="px-2 py-0.5 rounded-md bg-teal-50/70 text-teal-800 text-[11px] font-medium"
              >
                {{ capabilityLabel(cap) }}
              </span>
              <span
                v-if="plugin.endpoint"
                class="font-mono text-[11px] text-slate-500 ml-1"
                :data-testid="`plugin-endpoint-${plugin.manifest.id}`"
              >
                {{ plugin.endpoint }}
              </span>
            </div>

            <p
              v-if="plugin.health?.message && plugin.health.status !== 'healthy'"
              class="text-[11px] text-amber-700"
            >
              {{ plugin.health.message }}
            </p>
          </div>

          <div class="flex items-center gap-2 shrink-0">
            <UiButton
              v-if="adminWriteEnabled"
              variant="ghost"
              size="sm"
              :disabled="probingIds.has(plugin.manifest.id)"
              :data-testid="`plugin-probe-btn-${plugin.manifest.id}`"
              @click="handleProbe(plugin)"
            >
              <Icons name="activity" size="14" aria-hidden="true" />
              <span>{{ probingIds.has(plugin.manifest.id) ? '探测中…' : '健康探测' }}</span>
            </UiButton>

            <button
              v-if="adminWriteEnabled"
              type="button"
              class="px-2.5 py-1 rounded-lg text-xs font-medium transition-colors cursor-pointer disabled:opacity-50"
              :class="plugin.enabled ? 'bg-teal-50 text-teal-700 hover:bg-teal-100' : 'bg-slate-100 text-slate-600 hover:bg-slate-200'"
              :disabled="togglingIds.has(plugin.manifest.id)"
              :aria-pressed="plugin.enabled"
              :aria-label="`切换插件 ${plugin.manifest.display_name} 启用状态`"
              :data-testid="`plugin-toggle-btn-${plugin.manifest.id}`"
              @click="handleToggle(plugin)"
            >
              {{ plugin.enabled ? '已启用' : '已停用' }}
            </button>

            <template v-if="adminWriteEnabled && plugin.manifest.kind === 'external_sidecar'">
              <UiButton
                v-if="confirmingDeleteId !== plugin.manifest.id"
                variant="ghost"
                size="sm"
                :aria-label="`注销外部插件 ${plugin.manifest.display_name}`"
                :data-testid="`plugin-delete-btn-${plugin.manifest.id}`"
                @click="confirmingDeleteId = plugin.manifest.id"
              >
                <Icons name="trash" size="14" class="text-rose-500" aria-hidden="true" />
              </UiButton>
              <div v-else class="inline-flex items-center gap-1.5">
                <UiButton
                  variant="ghost"
                  size="sm"
                  :disabled="deletingIds.has(plugin.manifest.id)"
                  class="text-rose-600"
                  :data-testid="`plugin-confirm-delete-btn-${plugin.manifest.id}`"
                  @click="handleConfirmDelete(plugin)"
                >
                  确认注销
                </UiButton>
                <UiButton
                  variant="ghost"
                  size="sm"
                  @click="confirmingDeleteId = null"
                >
                  取消
                </UiButton>
              </div>
            </template>
          </div>
        </div>

        <!-- 内联折叠：热点分层配置 Schema 预览 -->
        <div class="pt-2 border-t border-slate-200/60">
          <button
            type="button"
            class="inline-flex items-center gap-1.5 text-xs font-medium text-slate-600 hover:text-slate-900 cursor-pointer"
            :aria-expanded="expandedSchemaIds.has(plugin.manifest.id)"
            :data-testid="`plugin-schema-toggle-${plugin.manifest.id}`"
            @click="toggleSchemaPreview(plugin.manifest.id)"
          >
            <Icons
              :name="expandedSchemaIds.has(plugin.manifest.id) ? 'chevron-down' : 'chevron-right'"
              size="14"
              aria-hidden="true"
            />
            <span>配置参数结构（热点分层 Schema）</span>
          </button>

          <UiCollapsible :open="expandedSchemaIds.has(plugin.manifest.id)">
            <div class="pt-3">
              <PluginSchemaForm
                :schema="plugin.config_schema"
                :readonly="true"
                :id-prefix="`plugin-preview-${plugin.manifest.id}`"
              />
            </div>
          </UiCollapsible>
        </div>
      </article>
    </div>
  </section>
</template>
