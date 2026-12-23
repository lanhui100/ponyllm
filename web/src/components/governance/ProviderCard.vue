<script setup lang="ts">
import { ref, computed, watch } from 'vue';
import type {
  ProviderView,
  ModelView,
  KeyView,
  KeyTestView,
  CreateModelPayload,
  UpdateModelPayload,
  CreateKeyPayload,
  UpdateKeyPayload,
  UpdateProviderPayload,
} from '../../types/admin';
import Icons from '../ui/Icons.vue';
import UiButton from '../ui/UiButton.vue';
import UiBadge from '../ui/UiBadge.vue';
import UiTooltip from '../ui/UiTooltip.vue';
import UiCollapsible from '../ui/UiCollapsible.vue';
import KeySubSection from './KeySubSection.vue';
import ModelSubSection from './ModelSubSection.vue';
import { formatStrategyLabel } from '../../utils/format';
import { toast } from '../../composables/useToast';
import { isAntigravityScope } from '../../utils/antigravityQuota';

const props = defineProps<{
  provider: ProviderView;
  models: ModelView[];
  keys: KeyView[];
  adminWriteEnabled: boolean;
  keyTestResults: Record<string, KeyTestView>;
  testingKeyIds: Set<string>;
  defaultExpanded?: boolean;
  onUpdateProvider?: (name: string, payload: UpdateProviderPayload) => Promise<unknown> | void;
  onDeleteModel?: (name: string, provider?: string) => Promise<void>;
  onBatchCreate?: (
    provider: string,
    ids: string[],
    onProgress: (done: number, total: number) => void,
  ) => Promise<{ added: number; skipped: number; failed: number }>;
  /**
   * 模型新增/更新的可等待执行器（由 GovernanceView 以 `@create-model` / `@update-model`
   * 绑定的 async 处理函数直接传入）。必须以**裸 prop 引用**原样透传给 ModelSubSection：
   * 经箭头/emit 转发会把返回的 Promise void 掉，子组件的 try/catch 便再也捕不到失败。
   */
  onCreateModel?: (payload: CreateModelPayload) => Promise<void>;
  onUpdateModel?: (name: string, payload: UpdateModelPayload) => Promise<void>;
}>();

const emit = defineEmits<{
  (e: 'delete-provider', name: string): Promise<void>;
  (e: 'delete-model', name: string): Promise<void>;
  (e: 'notice', message: string): void;
  (e: 'create-key', payload: CreateKeyPayload): Promise<void>;
  (e: 'update-key', id: string, payload: UpdateKeyPayload): Promise<void>;
  (e: 'delete-key', id: string): Promise<void>;
  (e: 'test-single-key', id: string): Promise<void>;
  (e: 'oauth-antigravity', providerName: string): void;
  (e: 'reauthorize', providerName: string, keyId: string): void;
  (e: 'cooldown-expired'): void;
}>();

const expanded = ref(props.defaultExpanded ?? true);

const isAntigravity = computed(() => {
  return isAntigravityScope(props.provider.name, props.provider.default_protocol);
});

const ANTIGRAVITY_PROTOCOL_OPTIONS = [
  { id: 'antigravity', label: 'Antigravity' },
] as const;

const STANDARD_PROTOCOL_OPTIONS = [
  { id: 'chat', label: 'OpenAI Chat' },
  { id: 'messages', label: 'Anthropic Messages' },
  { id: 'responses', label: 'OpenAI Responses' },
] as const;

const availableProtocols = computed(() => {
  return isAntigravity.value ? ANTIGRAVITY_PROTOCOL_OPTIONS : STANDARD_PROTOCOL_OPTIONS;
});

function getInitialProtocols(): string[] {
  if (isAntigravity.value) {
    return ['antigravity'];
  }
  const list: string[] = [];
  if (props.provider.chat_url || props.provider.default_protocol === 'chat') {
    list.push('chat');
  }
  if (
    props.provider.messages_url ||
    props.provider.default_protocol === 'messages' ||
    props.provider.default_protocol === 'anthropic'
  ) {
    list.push('messages');
  }
  if (props.provider.responses_url || props.provider.default_protocol === 'responses') {
    list.push('responses');
  }
  if (list.length === 0) {
    list.push('chat');
  }
  return list;
}

const activeProtocols = ref<string[]>(getInitialProtocols());
const customUrls = ref({
  chat: props.provider.chat_url || '',
  messages: props.provider.messages_url || '',
  responses: props.provider.responses_url || '',
});
const editStrategy = ref(props.provider.strategy || 'priority');
const editProxy = ref(props.provider.proxy || '');
const editEgressPoolText = ref((props.provider.egress_pool || []).join('\n'));
const editEgressStrategy = ref(props.provider.egress_strategy || 'round_robin');

// Per-field dirty flags: editing strategy or single proxy MUST NOT re-submit
// backend-redacted egress_pool entries or wipe an unread proxy.
const proxyTouched = ref(false);
const egressPoolTouched = ref(false);
const egressStrategyTouched = ref(false);
const anyEgressTouched = computed(
  () => proxyTouched.value || egressPoolTouched.value || egressStrategyTouched.value
);

const showL3Egress = ref(false);
const isEditingProtocols = ref(false);
const protocolsSaving = ref(false);

watch(
  () => props.provider,
  (p) => {
    if (isEditingProtocols.value) return;
    activeProtocols.value = getInitialProtocols();
    customUrls.value = {
      chat: p.chat_url || '',
      messages: p.messages_url || '',
      responses: p.responses_url || '',
    };
    editStrategy.value = p.strategy || 'priority';
    editProxy.value = p.proxy || '';
    editEgressPoolText.value = (p.egress_pool || []).join('\n');
    editEgressStrategy.value = p.egress_strategy || 'round_robin';
    proxyTouched.value = false;
    egressPoolTouched.value = false;
    egressStrategyTouched.value = false;
  },
  { deep: true }
);

function toggleProtocol(id: string) {
  if (!isEditingProtocols.value) return;
  const idx = activeProtocols.value.indexOf(id);
  if (idx > -1) {
    if (activeProtocols.value.length > 1) {
      activeProtocols.value.splice(idx, 1);
    }
  } else {
    activeProtocols.value.push(id);
  }
}

function cancelEditProtocols() {
  activeProtocols.value = getInitialProtocols();
  customUrls.value = {
    chat: props.provider.chat_url || '',
    messages: props.provider.messages_url || '',
    responses: props.provider.responses_url || '',
  };
  editStrategy.value = props.provider.strategy || 'priority';
  editProxy.value = props.provider.proxy || '';
  editEgressPoolText.value = (props.provider.egress_pool || []).join('\n');
  editEgressStrategy.value = props.provider.egress_strategy || 'round_robin';
  proxyTouched.value = false;
  egressPoolTouched.value = false;
  egressStrategyTouched.value = false;
  showL3Egress.value = false;
  isEditingProtocols.value = false;
}

/**
 * Validates an HTTP(S) proxy URL strictly: rejects whitespace/control chars,
 * enforces `http:` / `https:` (matching backend egress validator), and requires a hostname.
 */
function isValidHttpProxyUrl(raw: string): boolean {
  if (!raw || /\s/.test(raw)) {
    return false;
  }
  for (let i = 0; i < raw.length; i += 1) {
    const code = raw.charCodeAt(i);
    if (code <= 0x1f || code === 0x7f) {
      return false;
    }
  }
  try {
    const parsed = new URL(raw);
    return (parsed.protocol === 'http:' || parsed.protocol === 'https:') && parsed.hostname.length > 0;
  } catch {
    return false;
  }
}

/**
 * Redacts userinfo (`user:pass@`) and query/hash tokens from URLs displayed in L2 view mode
 * so backfilled `base_url` tokens never leak into the visible DOM.
 */
function redactUrlForDisplay(raw: string): string {
  try {
    const parsed = new URL(raw);
    const portSuffix = parsed.port ? `:${parsed.port}` : '';
    const cleanPath = parsed.pathname === '/' ? '' : parsed.pathname;
    return `${parsed.protocol}//${parsed.hostname}${portSuffix}${cleanPath}`;
  } catch {
    return raw.split('?')[0].split('#')[0];
  }
}

async function handleSaveProtocols() {
  if (!props.adminWriteEnabled) return;
  const urlRegex = /^https?:\/\//i;
  const chatVal = customUrls.value.chat.trim();
  const messagesVal = customUrls.value.messages.trim();
  const responsesVal = customUrls.value.responses.trim();

  if (activeProtocols.value.includes('chat') && chatVal && !urlRegex.test(chatVal)) {
    toast.warning('OpenAI Chat 专属 Base URL 必须以 http:// 或 https:// 开头');
    return;
  }
  if (activeProtocols.value.includes('messages') && messagesVal && !urlRegex.test(messagesVal)) {
    toast.warning('Anthropic Messages 专属 Base URL 必须以 http:// 或 https:// 开头');
    return;
  }
  if (activeProtocols.value.includes('responses') && responsesVal && !urlRegex.test(responsesVal)) {
    toast.warning('OpenAI Responses 专属 Base URL 必须以 http:// 或 https:// 开头');
    return;
  }

  const trimmedProxy = editProxy.value.trim();
  if (proxyTouched.value && trimmedProxy && !isValidHttpProxyUrl(trimmedProxy)) {
    toast.warning('出口代理 URL 格式无效（仅支持合法的 http:// 或 https:// 地址，不可含空白字符）');
    return;
  }

  const parsedPool = editEgressPoolText.value
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean);

  if (egressPoolTouched.value) {
    for (let idx = 0; idx < parsedPool.length; idx += 1) {
      const entry = parsedPool[idx];
      const lower = entry.toLowerCase();
      if (lower !== 'direct' && lower !== 'none' && !isValidHttpProxyUrl(entry)) {
        // Never echo the raw entry in toast to avoid leaking embedded proxy credentials.
        toast.warning(`出口池第 ${idx + 1} 行格式无效（仅支持 direct、none 或合法的 http(s):// 代理地址）`);
        return;
      }
    }
  }

  protocolsSaving.value = true;
  try {
    // 多选持久化：选中的协议若未填专属 URL，自动填入 base_url 做显式声明
    // （后端只认 default_protocol + 三个 per-protocol URL；纯胶囊选中不落盘，
    // 下次打开会回显丢失）。同 base 双通的上游派生结果一致，行为不变。
    const base = (props.provider.base_url || '').trim();
    const payload: UpdateProviderPayload = {
      strategy: editStrategy.value,
      default_protocol: activeProtocols.value[0] || 'chat',
      chat_url: activeProtocols.value.includes('chat') ? chatVal || base : '',
      messages_url: activeProtocols.value.includes('messages') ? messagesVal || base : '',
      responses_url: activeProtocols.value.includes('responses') ? responsesVal || base : '',
    };
    if (proxyTouched.value) {
      // Backend treats Some("") as clear and None/null as no-op.
      payload.proxy = trimmedProxy;
    }
    if (egressPoolTouched.value) {
      payload.egress_pool = parsedPool;
    }
    if (egressStrategyTouched.value) {
      payload.egress_strategy = editEgressStrategy.value;
    }
    await props.onUpdateProvider?.(props.provider.name, payload);
    proxyTouched.value = false;
    egressPoolTouched.value = false;
    egressStrategyTouched.value = false;
    showL3Egress.value = false;
    isEditingProtocols.value = false;
    toast.success('服务商配置已保存');
  } catch (err: unknown) {
    toast.error(`保存服务商配置失败: ${err instanceof Error ? err.message : String(err)}`);
  } finally {
    protocolsSaving.value = false;
  }
}

const hasCustomUrls = computed(() => {
  return Boolean(props.provider.chat_url || props.provider.messages_url || props.provider.responses_url);
});

/** L3 高级覆盖计数：仅在偏离默认行为时点亮暖橙色圆点，避免满屏高级参数干扰注意力。 */
const expertOverridesCount = computed(() => {
  let count = 0;
  const base = (props.provider.base_url || '').trim();
  if (props.provider.chat_url && props.provider.chat_url.trim() !== base) count += 1;
  if (props.provider.messages_url && props.provider.messages_url.trim() !== base) count += 1;
  if (props.provider.responses_url && props.provider.responses_url.trim() !== base) count += 1;
  if (props.provider.proxy && props.provider.proxy.trim()) count += 1;
  if (props.provider.egress_pool && props.provider.egress_pool.length > 0) count += 1;
  return count;
});

const hasEgressOverride = computed(() => {
  return Boolean(
    (props.provider.proxy && props.provider.proxy.trim()) ||
    (props.provider.egress_pool && props.provider.egress_pool.length > 0)
  );
});

const activeKeysCount = computed(() => {
  return props.keys.filter((k) => k.state === 'active').length;
});

function toggleQuickStrategyEdit() {
  expanded.value = true;
  isEditingProtocols.value = true;
}

async function handleDeleteProvider() {
  const confirmed = await toast.confirm({
    title: '删除服务商',
    message: `确定删除服务商 "${props.provider.name}" 吗？该操作将级联清理下属模型与密钥，在途请求不受影响。`,
    confirmText: '确认删除',
    cancelText: '取消',
    variant: 'destructive',
  });
  if (!confirmed) {
    return;
  }
  try {
    await emit('delete-provider', props.provider.name);
    toast.success(`服务商 "${props.provider.name}" 已成功删除`);
  } catch (err: unknown) {
    toast.error(`删除失败: ${err instanceof Error ? err.message : String(err)}`);
  }
}
</script>

<template>
  <div
    class="swiss-card mb-4"
    data-testid="provider-row"
  >
    <!-- 服务商一级卡片头部 (L1 热点一等常显) -->
    <div
      class="p-5 flex items-center justify-between gap-4 cursor-pointer hover:bg-[var(--surface-hover)] rounded-[var(--card-radius)] transition-colors select-none"
      @click="expanded = !expanded"
    >
      <!-- 左侧：厂商标识与摘要 -->
      <div class="flex items-center gap-3.5 min-w-0">
        <!-- 克制中性毛玻璃图标卡座 -->
        <div class="w-10 h-10 rounded-xl bg-[var(--surface-inset)] border border-[var(--border-subtle)] text-[var(--text-secondary)] flex items-center justify-center shrink-0">
          <Icons :name="isAntigravity ? 'zap' : 'globe'" size="18" />
        </div>

        <div class="min-w-0">
          <div class="flex items-center gap-2.5 flex-wrap">
            <span class="font-semibold text-[var(--text-primary)] text-[17px] tracking-[-0.02em] truncate">
              {{ provider.name }}
            </span>
            <UiTooltip content="点击修改服务商调度策略">
              <UiBadge
                variant="secondary"
                class="text-[12px] font-medium cursor-pointer hover:bg-[var(--surface-hover)] transition-colors"
                data-testid="provider-strategy-badge"
                @click.stop="toggleQuickStrategyEdit"
              >
                {{ formatStrategyLabel(provider.strategy) }}
              </UiBadge>
            </UiTooltip>
            <UiTooltip v-if="expertOverridesCount > 0" :content="`已自定义 ${expertOverridesCount} 项高级端点/出口参数`">
              <span
                class="inline-flex items-center gap-1.5 px-2.5 py-0.5 rounded-full text-[11px] font-medium bg-[var(--brand-50)] text-[var(--brand-700)] border border-[var(--brand-100)]"
                data-testid="provider-expert-modified-dot"
              >
                <span class="w-1.5 h-1.5 rounded-full bg-[var(--accent-primary)]" />
                {{ expertOverridesCount }} 项自定义
              </span>
            </UiTooltip>
          </div>

          <!-- 去除敏感明文 URL，仅在有默认模型时显示默认模型 -->
          <div v-if="provider.default_model" class="flex items-center gap-2 text-[13px] text-[var(--text-muted)] mt-1 truncate">
            <span>默认模型 <span class="font-mono text-[var(--text-secondary)] font-medium ml-1">{{ provider.default_model }}</span></span>
          </div>
        </div>
      </div>

      <!-- 右侧：概览徽标与一等纯图标操作组 -->
      <div class="flex items-center gap-2 shrink-0" @click.stop>
        <div class="hidden sm:flex items-center gap-2 mr-1.5">
          <span class="inline-flex items-center gap-1.5 px-2.5 py-1 rounded-full text-[12px] font-medium bg-[var(--surface-inset)] text-[var(--text-secondary)] border border-[var(--border-subtle)] select-none">
            <Icons name="layers" size="12" class="text-[var(--text-muted)]" />
            {{ models.length }} 模型
          </span>
          <span
            class="inline-flex items-center gap-1.5 px-2.5 py-1 rounded-full text-[12px] font-medium border select-none"
            :class="activeKeysCount > 0
              ? 'bg-[var(--status-success-bg)] text-[var(--status-success-fg)] border-[var(--status-success-border)]'
              : 'bg-[var(--surface-inset)] text-[var(--text-muted)] border-[var(--border-subtle)]'"
          >
            <span
              class="w-1.5 h-1.5 rounded-full shrink-0"
              :class="activeKeysCount > 0 ? 'bg-[var(--status-success-dot)]' : 'bg-[var(--text-muted)]'"
            />
            {{ activeKeysCount }}/{{ keys.length }} 密钥可用
          </span>
        </div>

        <!-- 删除服务商 -->
        <UiTooltip content="删除该服务商">
          <UiButton
            variant="ghost"
            size="icon"
            aria-label="删除该服务商"
            :disabled="!adminWriteEnabled"
            data-testid="delete-provider-btn"
            class="text-[var(--text-muted)] hover:text-[var(--status-danger-fg)] hover:bg-[var(--status-danger-bg)]"
            @click="handleDeleteProvider"
          >
            <Icons name="trash" size="15" />
          </UiButton>
        </UiTooltip>

        <!-- 展开/折叠切换 -->
        <UiButton
          variant="ghost"
          size="icon"
          :aria-label="expanded ? '收起服务商详情' : '展开服务商详情'"
          class="text-[var(--text-muted)] hover:text-[var(--text-primary)]"
          @click="expanded = !expanded"
        >
          <Icons :name="expanded ? 'chevron-down' : 'chevron-right'" size="16" />
        </UiButton>
      </div>
    </div>

    <!-- 二级折叠展开区域 (L2 运维配置 + L3 专家折叠) -->
    <UiCollapsible :open="expanded">
      <div class="px-5 pb-5 pt-3.5 border-t border-[var(--border-subtle)] bg-[var(--surface-inset)]/45 space-y-4">
        <!-- 模型协议选择器与专属端点 (L2 常用胶囊 + L3 专家出口折叠) -->
        <div class="pt-1 space-y-2" data-testid="protocol-section">
          <div class="flex items-center justify-between min-h-[32px] pb-1">
            <div class="flex items-center gap-2 text-sm font-semibold text-[var(--text-primary)] leading-6">
              <Icons name="sliders" size="15" class="text-[var(--text-secondary)]" />
              协议与调度配置
              <UiTooltip content="配置该服务商支持的模型协议端点，以及密钥池的多账号调度算法">
                <Icons name="info" size="13" class="text-[var(--text-muted)] cursor-pointer" />
              </UiTooltip>
            </div>

            <div v-if="adminWriteEnabled">
              <UiButton
                v-if="!isEditingProtocols"
                variant="ghost"
                size="sm"
                class="text-[var(--text-secondary)] hover:text-[var(--text-primary)] hover:bg-[var(--surface-elevated)]/40 font-medium px-2.5 py-1 text-[13px]"
                data-testid="edit-protocols-btn"
                @click="isEditingProtocols = true"
              >
                配置端点与调度
              </UiButton>
              <div v-else class="flex items-center gap-1.5">
                <UiButton
                  variant="ghost"
                  size="sm"
                  class="font-medium px-2.5 py-1 text-[13px]"
                  @click="cancelEditProtocols"
                >
                  取消
                </UiButton>
                <UiButton
                  size="sm"
                  class="font-medium px-2.5 py-1 text-[13px]"
                  :disabled="protocolsSaving || !adminWriteEnabled"
                  data-testid="save-protocols-btn"
                  @click="handleSaveProtocols"
                >
                  {{ protocolsSaving ? '保存中...' : '保存' }}
                </UiButton>
              </div>
            </div>
          </div>

          <!-- 非下拉多选协议药丸胶囊 -->
          <div class="flex flex-wrap gap-2 items-center">
            <button
              v-for="proto in availableProtocols"
              :key="proto.id"
              type="button"
              :disabled="!isEditingProtocols"
              :data-testid="`protocol-pill-${proto.id}`"
              class="px-3 py-1.5 rounded-lg text-[13px] font-medium transition-[color,background-color,border-color,box-shadow,transform,opacity] inline-flex items-center gap-2 border select-none"
              :class="[
                activeProtocols.includes(proto.id)
                  ? 'bg-[var(--action-primary-bg)] text-[var(--action-primary-fg)] border-transparent shadow-2xs font-semibold'
                  : 'bg-[var(--surface-l2)] text-[var(--text-secondary)] border-[var(--border-subtle)] hover:border-[var(--border-strong)]',
                isEditingProtocols ? 'cursor-pointer' : 'cursor-default opacity-90'
              ]"
              @click="toggleProtocol(proto.id)"
            >
              <span
                class="w-2 h-2 rounded-full"
                :class="activeProtocols.includes(proto.id) ? 'bg-[var(--accent-primary)]' : 'bg-[var(--text-muted)]/40'"
              />
              {{ proto.label }}
            </button>
          </div>

          <!-- 专属 URL 输入字段折叠与策略配置 (编辑态) / 概览行 (展示态) -->
          <div v-if="isEditingProtocols" class="pt-2 space-y-2.5">
            <div>
              <label class="block text-xs font-medium text-[var(--text-secondary)] mb-1">密钥池调度算法 (Routing Strategy)</label>
              <select
                v-model="editStrategy"
                class="w-full bg-[var(--surface-inset)] border border-[var(--border-subtle)] rounded-lg px-3 py-1.5 text-xs text-[var(--text-primary)] focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500 focus:bg-[var(--surface-elevated)]"
                data-testid="provider-strategy-select"
              >
                <option value="priority">主备优先级 (Priority·推荐，一个耗尽再切下一个)</option>
                <option value="round_robin">轮询调度 (Round Robin·每次请求循环切换)</option>
                <option value="weighted_round_robin">加权轮询 (Weighted Round Robin·按权重比例分流)</option>
              </select>
            </div>
            <div v-if="activeProtocols.includes('chat')">
              <label class="block text-xs font-medium text-[var(--text-secondary)]">OpenAI Chat 专属 Base URL</label>
              <input
                v-model="customUrls.chat"
                type="url"
                placeholder="未单独覆盖时统一走 Base URL"
                class="w-full bg-[var(--surface-inset)] border border-[var(--border-subtle)] rounded-lg px-3 py-2 text-sm text-[var(--text-primary)] focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500 focus:bg-[var(--surface-elevated)]"
                data-testid="chat-url-input"
              />
            </div>
            <div v-if="activeProtocols.includes('messages')">
              <label class="block text-xs font-medium text-[var(--text-secondary)]">Anthropic Messages 专属 Base URL</label>
              <input
                v-model="customUrls.messages"
                type="url"
                placeholder="未单独覆盖时统一走 Base URL"
                class="w-full bg-[var(--surface-inset)] border border-[var(--border-subtle)] rounded-lg px-3 py-2 text-sm text-[var(--text-primary)] focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500 focus:bg-[var(--surface-elevated)]"
                data-testid="messages-url-input"
              />
            </div>
            <div v-if="activeProtocols.includes('responses')">
              <label class="block text-xs font-medium text-[var(--text-secondary)]">OpenAI Responses 专属 Base URL</label>
              <input
                v-model="customUrls.responses"
                type="url"
                placeholder="未单独覆盖时统一走 Base URL"
                class="w-full bg-[var(--surface-inset)] border border-[var(--border-subtle)] rounded-lg px-3 py-2 text-sm text-[var(--text-primary)] focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500 focus:bg-[var(--surface-elevated)]"
                data-testid="responses-url-input"
              />
            </div>

            <!-- L3 专家折叠：出口代理与多出口池（默认折叠，非默认时点亮暖橙圆点） -->
            <div class="pt-1.5 border-t border-[var(--border-row)]">
              <button
                type="button"
                class="inline-flex items-center gap-1.5 text-xs font-medium text-[var(--text-secondary)] hover:text-[var(--text-primary)] cursor-pointer select-none py-0.5"
                :aria-expanded="showL3Egress"
                data-testid="provider-l3-egress-toggle"
                @click="showL3Egress = !showL3Egress"
              >
                <Icons :name="showL3Egress ? 'chevron-down' : 'chevron-right'" size="13" />
                <span>高级出口与代理池</span>
                <span
                  v-if="hasEgressOverride || anyEgressTouched"
                  class="w-1.5 h-1.5 rounded-full bg-brand-500"
                  title="已自定义出口代理"
                />
              </button>

              <UiCollapsible :open="showL3Egress">
                <div class="mt-2 p-3 rounded-lg bg-[var(--surface-inset)] border border-[var(--border-subtle)] space-y-2.5">
                  <div>
                    <label class="block text-xs font-medium text-[var(--text-secondary)] mb-1">默认单出口代理 (HTTP/HTTPS Proxy URL)</label>
                    <input
                      v-model="editProxy"
                      type="text"
                      placeholder="留空清空并直连，如 http://127.0.0.1:7890"
                      class="w-full bg-[var(--surface-inset)] border border-[var(--border-subtle)] rounded-lg px-3 py-1.5 text-xs font-mono text-[var(--text-primary)] focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500 focus:bg-[var(--surface-elevated)]"
                      data-testid="provider-proxy-input"
                      @input="proxyTouched = true"
                    />
                  </div>
                  <div>
                    <label class="block text-xs font-medium text-[var(--text-secondary)] mb-1">多出口轮询池 (每行一个，支持 direct / none 或 http(s):// 代理)</label>
                    <textarea
                      v-model="editEgressPoolText"
                      rows="2"
                      placeholder="direct&#10;http://127.0.0.1:8899"
                      class="w-full bg-[var(--surface-inset)] border border-[var(--border-subtle)] rounded-lg px-3 py-1.5 text-xs font-mono text-[var(--text-primary)] focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500 focus:bg-[var(--surface-elevated)] resize-y"
                      data-testid="provider-egress-pool-input"
                      @input="egressPoolTouched = true"
                    />
                  </div>
                  <div>
                    <label class="block text-xs font-medium text-[var(--text-secondary)] mb-1">出口轮询策略</label>
                    <select
                      v-model="editEgressStrategy"
                      class="w-full bg-[var(--surface-inset)] border border-[var(--border-subtle)] rounded-lg px-3 py-1.5 text-xs text-[var(--text-primary)] focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500 focus:bg-[var(--surface-elevated)]"
                      data-testid="provider-egress-strategy-select"
                      @change="egressStrategyTouched = true"
                    >
                      <option value="round_robin">轮询 (round_robin)</option>
                      <option value="priority">主备优先 (priority)</option>
                    </select>
                  </div>
                </div>
              </UiCollapsible>
            </div>
          </div>
          <div v-else-if="hasCustomUrls || hasEgressOverride" class="pt-1.5 text-xs text-[var(--text-muted)] space-y-1 font-mono">
            <div v-if="provider.chat_url" class="truncate" :title="redactUrlForDisplay(provider.chat_url)">Chat 端点: {{ redactUrlForDisplay(provider.chat_url) }}</div>
            <div v-if="provider.messages_url" class="truncate" :title="redactUrlForDisplay(provider.messages_url)">Messages 端点: {{ redactUrlForDisplay(provider.messages_url) }}</div>
            <div v-if="provider.responses_url" class="truncate" :title="redactUrlForDisplay(provider.responses_url)">Responses 端点: {{ redactUrlForDisplay(provider.responses_url) }}</div>
            <div v-if="provider.egress_pool && provider.egress_pool.length > 0" class="truncate text-[var(--text-muted)]">
              出口池: {{ provider.egress_pool.length }} 节点 ({{ provider.egress_strategy || 'round_robin' }})
            </div>
            <div v-else-if="provider.proxy" class="truncate text-[var(--text-muted)]">
              出口代理: 已配置
            </div>
          </div>
        </div>

        <!-- 密钥子区域 (默认折叠，去除多层背景嵌套，融入父层) -->
        <div class="pt-1">
          <KeySubSection
            :provider-name="provider.name"
            :provider-default-protocol="provider.default_protocol"
            :keys="keys"
            :admin-write-enabled="adminWriteEnabled"
            :key-test-results="keyTestResults"
            :testing-key-ids="testingKeyIds"
            @create="(payload) => emit('create-key', payload)"
            @update="(id, payload) => emit('update-key', id, payload)"
            @delete="(id) => emit('delete-key', id)"
            @test-single="(id) => emit('test-single-key', id)"
            @oauth-antigravity="(name) => emit('oauth-antigravity', name)"
            @reauthorize="(name, keyId) => emit('reauthorize', name, keyId)"
            @cooldown-expired="emit('cooldown-expired')"
          />
        </div>

        <!-- 模型子区域 (默认折叠，去除多层背景嵌套，融入父层) -->
        <div class="pt-1">
          <ModelSubSection
            :provider-name="provider.name"
            :models="models"
            :default-proxy="provider.proxy || (provider.egress_pool && provider.egress_pool.find((p: string) => p && p !== 'direct')) || undefined"
            :on-delete-model="onDeleteModel"
            :on-batch-create="onBatchCreate"
            :admin-write-enabled="adminWriteEnabled"
            :on-create-model="onCreateModel"
            :on-update-model="onUpdateModel"
            @delete="(name) => emit('delete-model', name)"
            @notice="(message) => emit('notice', message)"
          />
        </div>
      </div>
    </UiCollapsible>
  </div>
</template>
