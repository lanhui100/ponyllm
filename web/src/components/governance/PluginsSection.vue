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
    return {
      label: '已停用',
      cls: 'bg-[var(--surface-inset)] text-[var(--text-muted)]',
      dot: 'bg-[var(--text-muted)]/60',
    };
  }
  const status: PluginHealthStatus | undefined = plugin.health?.status;
  if (status === 'healthy') {
    const lat = typeof plugin.health?.latency_ms === 'number' ? ` · ${plugin.health.latency_ms}ms` : '';
    return {
      label: `健康${lat}`,
      cls: 'bg-[var(--status-success-bg)] text-[var(--status-success-fg)]',
      dot: 'bg-[var(--status-success-dot)]',
    };
  }
  if (status === 'degraded') {
    return {
      label: '降级',
      cls: 'bg-[var(--status-warning-bg)] text-[var(--status-warning-fg)]',
      dot: 'bg-[var(--status-warning-dot)]',
    };
  }
  if (status === 'unhealthy') {
    return {
      label: '异常',
      cls: 'bg-[var(--status-danger-bg)] text-[var(--status-danger-fg)]',
      dot: 'bg-[var(--status-danger-dot)]',
    };
  }
  return {
    label: '运行中',
    cls: 'bg-[var(--status-success-bg)] text-[var(--status-success-fg)]',
    dot: 'bg-[var(--status-success-dot)]',
  };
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
      `${updated.manifest.display_name} 已${updated.enabled ? '启用' : '停用'}`,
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
  <!-- 统一单层毛玻璃容器：消除头卡 + 表单卡 + 插件卡多层堆叠 -->
  <section class="swiss-card overflow-hidden" data-testid="plugins-section">
    <!-- 顶部标题与操作栏 -->
    <div class="px-6 py-5 flex flex-wrap items-start justify-between gap-4 border-b border-[var(--border-row)]">
      <div class="space-y-1 min-w-0">
        <div class="flex flex-wrap items-center gap-2.5">
          <h2 class="text-[15px] font-semibold text-[var(--text-primary)] tracking-[-0.01em] flex items-center gap-2">
            <Icons name="cpu" size="16" class="text-[var(--accent-primary)]" />
            插件与扩展能力
          </h2>
          <span class="text-xs text-[var(--text-muted)] tabular-nums">
            共 {{ plugins.length }} 个（内置 {{ builtinCount }} · Sidecar {{ externalCount }}）
          </span>
        </div>
        <p class="text-xs text-[var(--text-muted)] leading-relaxed">
          管理内置核心能力与外部 HTTP Sidecar 扩展，按需展开查看配置参数结构。
        </p>
      </div>

      <div class="flex items-center gap-2 shrink-0">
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

    <!-- 内联折叠注册区（单层嵌入式轻底色，无叠层外边框） -->
    <UiCollapsible v-if="adminWriteEnabled" :open="showRegisterForm">
      <form
        class="px-6 py-4 bg-[var(--surface-inset)] border-b border-[var(--border-row)] space-y-3"
        data-testid="plugins-register-form"
        @submit.prevent="handleRegisterSidecar"
      >
        <div class="flex flex-wrap items-center justify-between gap-2">
          <div class="text-xs font-semibold text-[var(--text-primary)]">注册外部 Sidecar 插件</div>
          <span class="text-[11px] text-[var(--text-muted)]">仅允许本机环回 HTTP 或受信任 HTTPS 端点</span>
        </div>

        <div class="grid grid-cols-1 md:grid-cols-2 gap-3">
          <div class="space-y-1">
            <label for="sidecar-endpoint-input" class="text-xs font-medium text-[var(--text-secondary)]">
              Sidecar 端点 URL <span class="text-[var(--accent-primary)]" aria-hidden="true">*</span>
            </label>
            <input
              id="sidecar-endpoint-input"
              v-model="sidecarEndpoint"
              type="text"
              placeholder="http://127.0.0.1:9101"
              class="w-full px-3 py-1.5 text-xs font-mono bg-[var(--surface-elevated)] border border-[var(--border-subtle)] rounded-lg text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:outline-none focus:border-[var(--focus-ring)]"
              data-testid="sidecar-endpoint-input"
            />
          </div>

          <div class="space-y-1">
            <label for="sidecar-secret-input" class="text-xs font-medium text-[var(--text-secondary)]">
              共享密钥（可选 Bearer Token）
            </label>
            <input
              id="sidecar-secret-input"
              v-model="sidecarSecret"
              type="password"
              autocomplete="off"
              placeholder="留空则不附带鉴权头"
              class="w-full px-3 py-1.5 text-xs bg-[var(--surface-elevated)] border border-[var(--border-subtle)] rounded-lg text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:outline-none focus:border-[var(--focus-ring)]"
              data-testid="sidecar-secret-input"
            />
          </div>
        </div>

        <p v-if="formError" class="text-xs text-[var(--status-danger-fg)]" role="alert" data-testid="sidecar-form-error">
          {{ formError }}
        </p>

        <div class="flex items-center justify-end gap-2 pt-0.5">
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
      class="px-6 py-4 bg-[var(--status-danger-bg)] border-b border-[var(--status-danger-border)] text-xs text-[var(--status-danger-fg)] flex items-center justify-between"
      role="alert"
      data-testid="plugins-error"
    >
      <span>{{ error }}</span>
      <UiButton variant="ghost" size="sm" @click="fetchPlugins()">重试</UiButton>
    </div>

    <!-- 首次加载态 -->
    <div
      v-else-if="loading && plugins.length === 0"
      class="px-6 py-12 text-center text-xs text-[var(--text-muted)]"
      data-testid="plugins-loading"
    >
      正在加载已注册插件…
    </div>

    <!-- 空状态 -->
    <div
      v-else-if="plugins.length === 0"
      class="px-6 py-14 text-center"
      data-testid="plugins-empty"
    >
      <p class="text-sm font-semibold text-[var(--text-primary)]">暂无已注册插件</p>
      <p class="text-xs text-[var(--text-muted)] mt-1">后端启动时会自动加载内置插件，或通过上方注册外部 Sidecar。</p>
    </div>

    <!-- 极简分隔线列表 -->
    <div v-else class="divide-y divide-[var(--border-row)]" data-testid="plugins-list">
      <article
        v-for="plugin in plugins"
        :key="plugin.manifest.id"
        class="px-6 py-4 space-y-3 transition-colors hover:bg-[var(--surface-hover)]/50"
        :data-testid="`plugin-card-${plugin.manifest.id}`"
      >
        <div class="flex flex-wrap items-start justify-between gap-4">
          <div class="space-y-1.5 min-w-0 flex-1">
            <div class="flex flex-wrap items-center gap-2">
              <h3 class="text-sm font-semibold text-[var(--text-primary)]">
                {{ plugin.manifest.display_name }}
              </h3>
              <span class="font-mono text-[11px] text-[var(--text-muted)]">
                {{ plugin.manifest.id }} · v{{ plugin.manifest.version }}
              </span>
              <span
                class="px-2 py-0.5 rounded-md text-[11px] font-medium"
                :class="
                  plugin.manifest.kind === 'external_sidecar'
                    ? 'bg-[var(--brand-50)] text-[var(--accent-primary)]'
                    : 'bg-[var(--surface-inset)] text-[var(--text-secondary)]'
                "
              >
                {{ plugin.manifest.kind === 'external_sidecar' ? 'Sidecar' : '内置' }}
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

            <p v-if="plugin.manifest.description" class="text-xs text-[var(--text-secondary)] leading-relaxed">
              {{ plugin.manifest.description }}
            </p>

            <div class="flex flex-wrap items-center gap-1.5 pt-0.5">
              <span
                v-for="cap in plugin.manifest.capabilities"
                :key="cap"
                class="px-2 py-0.5 rounded-md bg-[var(--surface-inset)] text-[var(--text-secondary)] text-[11px] font-medium"
              >
                {{ capabilityLabel(cap) }}
              </span>
              <span
                v-if="plugin.endpoint"
                class="font-mono text-[11px] text-[var(--text-muted)] ml-1"
                :data-testid="`plugin-endpoint-${plugin.manifest.id}`"
              >
                {{ plugin.endpoint }}
              </span>
            </div>

            <p
              v-if="plugin.health?.message && plugin.health.status !== 'healthy'"
              class="text-[11px] text-[var(--status-warning-fg)]"
            >
              {{ plugin.health.message }}
            </p>
          </div>

          <!-- 右侧精简操作组：探测 + 直观拨动开关 + 注销 -->
          <div class="flex items-center gap-2 shrink-0">
            <UiButton
              v-if="adminWriteEnabled"
              variant="ghost"
              size="sm"
              class="h-8 px-2.5 text-xs text-[var(--text-secondary)] hover:text-[var(--text-primary)]"
              :disabled="probingIds.has(plugin.manifest.id)"
              :data-testid="`plugin-probe-btn-${plugin.manifest.id}`"
              @click="handleProbe(plugin)"
            >
              <Icons name="activity" size="13" aria-hidden="true" />
              <span>{{ probingIds.has(plugin.manifest.id) ? '探测中…' : '探测' }}</span>
            </UiButton>

            <button
              v-if="adminWriteEnabled"
              type="button"
              role="switch"
              class="relative inline-flex h-6 w-10 items-center rounded-full transition-colors duration-150 cursor-pointer disabled:opacity-50 focus:outline-none focus-visible:ring-2 focus-visible:ring-[var(--focus-ring)]/40"
              :class="plugin.enabled ? 'bg-[var(--status-success-dot)]' : 'bg-[var(--surface-track)]'"
              :disabled="togglingIds.has(plugin.manifest.id)"
              :aria-checked="plugin.enabled"
              :aria-pressed="plugin.enabled"
              :aria-label="`切换插件 ${plugin.manifest.display_name} 启用状态`"
              :title="plugin.enabled ? '点击停用' : '点击启用'"
              :data-testid="`plugin-toggle-btn-${plugin.manifest.id}`"
              @click="handleToggle(plugin)"
            >
              <span
                class="inline-block h-4 w-4 transform rounded-full bg-[var(--surface-elevated)] shadow-xs transition-transform duration-150"
                :class="plugin.enabled ? 'translate-x-5' : 'translate-x-1'"
              />
              <span class="sr-only">{{ plugin.enabled ? '已启用' : '已停用' }}</span>
            </button>

            <template v-if="adminWriteEnabled && plugin.manifest.kind === 'external_sidecar'">
              <UiButton
                v-if="confirmingDeleteId !== plugin.manifest.id"
                variant="ghost"
                size="sm"
                class="h-8 w-8 p-0 text-[var(--text-muted)] hover:text-[var(--status-danger-fg)] hover:bg-[var(--status-danger-bg)]"
                :aria-label="`注销外部插件 ${plugin.manifest.display_name}`"
                :data-testid="`plugin-delete-btn-${plugin.manifest.id}`"
                @click="confirmingDeleteId = plugin.manifest.id"
              >
                <Icons name="trash" size="14" aria-hidden="true" />
              </UiButton>
              <div v-else class="inline-flex items-center gap-1">
                <UiButton
                  variant="ghost"
                  size="sm"
                  :disabled="deletingIds.has(plugin.manifest.id)"
                  class="text-xs text-[var(--status-danger-fg)] hover:bg-[var(--status-danger-bg)]"
                  :data-testid="`plugin-confirm-delete-btn-${plugin.manifest.id}`"
                  @click="handleConfirmDelete(plugin)"
                >
                  确认注销
                </UiButton>
                <UiButton
                  variant="ghost"
                  size="sm"
                  class="text-xs"
                  @click="confirmingDeleteId = null"
                >
                  取消
                </UiButton>
              </div>
            </template>
          </div>
        </div>

        <!-- 折叠配置 Schema 预览：简洁触发器 + 无边框轻凹槽 -->
        <div>
          <button
            type="button"
            class="inline-flex items-center gap-1.5 text-xs font-medium text-[var(--text-muted)] hover:text-[var(--text-primary)] transition-colors cursor-pointer"
            :aria-expanded="expandedSchemaIds.has(plugin.manifest.id)"
            :data-testid="`plugin-schema-toggle-${plugin.manifest.id}`"
            @click="toggleSchemaPreview(plugin.manifest.id)"
          >
            <Icons
              :name="expandedSchemaIds.has(plugin.manifest.id) ? 'chevron-down' : 'chevron-right'"
              size="13"
              aria-hidden="true"
            />
            <span>配置参数结构</span>
          </button>

          <UiCollapsible :open="expandedSchemaIds.has(plugin.manifest.id)">
            <div class="mt-3 rounded-xl bg-[var(--surface-inset)] p-4">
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
