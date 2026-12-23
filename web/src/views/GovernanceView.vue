<script setup lang="ts">
import { ref, computed, watch, onMounted, onUnmounted } from 'vue';
import { useAdminConfig } from '../composables/useAdminConfig';
import NavBar from '../components/NavBar.vue';
import PageShell from '../components/ui/PageShell.vue';
import UiPageHeader from '../components/ui/UiPageHeader.vue';
import ProviderCard from '../components/governance/ProviderCard.vue';
import StrategySection from '../components/governance/StrategySection.vue';
import AggregateModelSection from '../components/governance/AggregateModelSection.vue';
import CredentialsSection from '../components/governance/CredentialsSection.vue';
import PluginsSection from '../components/governance/PluginsSection.vue';
import SkillInstallCard from '../components/governance/SkillInstallCard.vue';
import GovernanceSkeleton from '../components/GovernanceSkeleton.vue';
import KeySecretModal from '../components/governance/KeySecretModal.vue';
import ConflictModal from '../components/governance/ConflictModal.vue';
import Icons from '../components/ui/Icons.vue';
import UiButton from '../components/ui/UiButton.vue';
import UiBadge from '../components/ui/UiBadge.vue';
import UiTooltip from '../components/ui/UiTooltip.vue';
import UiCollapsible from '../components/ui/UiCollapsible.vue';
import type { CreateProviderPayload } from '../types/admin';
import { toast } from '../composables/useToast';

const {
  providers,
  models,
  keys,
  configVersion,
  loading,
  error,
  overview,
  adminWriteEnabled,
  conflictDetected,
  createdKeyResult,
  keyTestResults,
  testingKeyIds,
  proxyStatus,
  batchTesting,
  fetchAll,
  refreshSilent,
  fetchProxyStatus,
  saveProvider,
  editProvider,
  removeProvider,
  saveModel,
  editModel,
  removeModel,
  addKey,
  editKey,
  removeKey,
  testSingleKey,
  batchTestAllKeys,
  autoModels,
  saveAutoModels,
  aggregateModels,
  saveAggregateModels,
  clearConflict,
  clearCreatedKeyResult,
  getAntigravityAuthUrl,
  getAntigravityPending,
  authorizeAntigravity,
} = useAdminConfig({ autoFetch: true });

type TabType = 'providers' | 'strategy' | 'credentials' | 'plugins';
const currentTab = ref<TabType>('providers');

/** L1 热点告警过滤：仅看存在冷却或禁用密钥的服务商。 */
const showOnlyAlertProviders = ref(false);

const activeKeysTotal = computed(() => keys.value.filter((k) => k.state === 'active').length);
const alertKeysTotal = computed(() => keys.value.filter((k) => k.state !== 'active').length);

watch(alertKeysTotal, (count) => {
  if (count === 0) {
    showOnlyAlertProviders.value = false;
  }
});

const visibleProviders = computed(() => {
  if (!showOnlyAlertProviders.value || alertKeysTotal.value === 0) {
    return providers.value;
  }
  const alertProviderNames = new Set(
    keys.value.filter((k) => k.state !== 'active').map((k) => k.provider),
  );
  return providers.value.filter((p) => alertProviderNames.has(p.name));
});

/** Auth compatibility mode echo (F4 banner): surfaces `strict` before it locks out legacy clients. */
const authCompat = computed(() => overview.value?.auth_compat ?? 'dual');

/**
 * 首屏骨架：首次加载且列表仍空、无错误时展示。
 * 已有列表后的刷新走按钮 spinner，不閃骨架；error 时优先错误横幅。
 */
const showSkeleton = computed(() => {
  return loading.value && providers.value.length === 0 && !error.value;
});

/** 轻量 toast（单条，自动消失，接入全局中央毛玻璃 Toast）。 */
function showToast(message: string, ms = 3500) {
  toast.info(message, { duration: ms });
}

/** 上游名单批量添加：逐个复用 saveModel（版本控制内聚），409 记为跳过。 */
async function batchCreateModels(
  provider: string,
  ids: string[],
  onProgress: (done: number, total: number) => void,
): Promise<{ added: number; skipped: number; failed: number }> {
  let added = 0;
  let skipped = 0;
  let failed = 0;
  for (let i = 0; i < ids.length; i += 1) {
    try {
      await saveModel({
        name: ids[i],
        provider,
        tier: 'Smart',
        context_window: '256k',
        max_output: '128k',
        thinking_default: 'Off',
        thinking_max: 'High',
        input_types: ['text', 'image'],
        output_types: ['text'],
      });
      added += 1;
    } catch (err: unknown) {
      const msg = err instanceof Error ? err.message : String(err);
      if (/409|already exists|已存在/.test(msg)) {
        skipped += 1;
      } else {
        failed += 1;
      }
    }
    onProgress(i + 1, ids.length);
  }
  return { added, skipped, failed };
}

type ProviderMode = 'standard' | 'antigravity';
const newProviderMode = ref<ProviderMode>('standard');
const showAgAdvanced = ref(false);

// 行内新建服务商状态
const isAddingProvider = ref(false);
const providerSubmitting = ref(false);
const providerFormError = ref<string | null>(null);

const newProviderForm = ref<CreateProviderPayload>({
  name: '',
  base_url: 'https://tokens.ponyjob.top/v1',
  default_model: '',
  strategy: 'priority',
  billing_mode: 'metered',
  input_price: 0,
  cached_price: 0,
  output_price: 0,
});
const newProviderProtocols = ref<string[]>(['chat']);
const newProviderCustomUrls = ref({
  chat: '',
  messages: '',
  responses: '',
});

// Antigravity OAuth 专属表单状态
const antigravityForm = ref({
  provider: 'antigravity',
  id: '',
  code_or_url: '',
  priority: 1,
  weight: 10,
});
// 重新授权目标：非空时表示当前 OAuth 流程是"重新授权已禁用账号"而非新建
const reauthorizeTarget = ref<{ provider: string; keyId: string } | null>(null);
const antigravityAuthUrl = ref('');
const fetchingAuthUrl = ref(false);
const authUrlCopied = ref(false);
const probingProxy = ref(false);
const copiedPproxyOn = ref(false);
const oauthWaiting = ref(false);
const oauthState = ref<string | null>(null);
const oauthPopupRef = ref<Window | null>(null);
let pollTimer: ReturnType<typeof setInterval> | null = null;

async function probeProxy() {
  probingProxy.value = true;
  try {
    await fetchProxyStatus();
  } finally {
    probingProxy.value = false;
  }
}

async function copyPproxyOn() {
  if (typeof navigator !== 'undefined' && navigator.clipboard) {
    await navigator.clipboard.writeText('pproxy on');
    copiedPproxyOn.value = true;
    setTimeout(() => {
      copiedPproxyOn.value = false;
    }, 2000);
  }
}

// 服务端 auth-url 返回的回环 redirect_uri（默认 http://localhost:51121/oauth2callback）。
// 前端不硬编码端口，避免与服务端 DEFAULT_ANTIGRAVITY_OAUTH_REDIRECT_PORT 漂移；
// 授权载荷也不再发送 redirect_uri——服务端会优先采用粘贴回调 URL 里的 redirect_uri
// （即 Google 实际绑定 code 的那个），保证换票时 §4.1.3 一致。
const oauthRedirectUri = ref<string | null>(null);

async function checkClipboardForOAuthCode() {
  if (!oauthWaiting.value) return;
  if (antigravityForm.value.code_or_url.trim()) return;
  try {
    if (typeof navigator !== 'undefined' && navigator.clipboard && typeof navigator.clipboard.readText === 'function') {
      const clipText = (await navigator.clipboard.readText()).trim();
      if (!clipText) return;
      // If clipboard contains code parameter or oauth2callback url
      if (clipText.includes('oauth2callback') || clipText.includes('code=') || (clipText.startsWith('4/') && clipText.length > 20)) {
        antigravityForm.value.code_or_url = clipText;
        showToast('已自动从剪贴板捕获授权凭据，正在换票...');
        void handleAuthorizeAntigravity();
      }
    }
  } catch {
    // Clipboard permission denied or unavailable - ignore silently
  }
}

function handleWindowFocus() {
  void checkClipboardForOAuthCode();
}

function cleanupOAuthSession() {
  oauthWaiting.value = false;
  oauthState.value = null;
  oauthRedirectUri.value = null;
  oauthPopupRef.value = null;
  if (pollTimer) {
    clearInterval(pollTimer);
    pollTimer = null;
  }
  if (typeof window !== 'undefined') {
    window.removeEventListener('focus', handleWindowFocus);
  }
}

async function loadAntigravityAuthUrl() {
  fetchingAuthUrl.value = true;
  try {
    const res = await getAntigravityAuthUrl();
    antigravityAuthUrl.value = res.auth_url;
    oauthState.value = res.state;
    oauthRedirectUri.value = res.redirect_uri ?? null;
  } catch (err: unknown) {
    providerFormError.value = `获取授权链接失败: ${err instanceof Error ? err.message : String(err)}`;
  } finally {
    fetchingAuthUrl.value = false;
  }
}

async function switchToAntigravityMode() {
  newProviderMode.value = 'antigravity';
  providerFormError.value = null;
  if (!antigravityAuthUrl.value) {
    await loadAntigravityAuthUrl();
  }
  void fetchProxyStatus().catch(() => {});
}

async function fetchAndOpenAuthUrl() {
  fetchingAuthUrl.value = true;
  providerFormError.value = null;
  try {
    const res = await getAntigravityAuthUrl();
    antigravityAuthUrl.value = res.auth_url;
    oauthState.value = res.state;
    oauthRedirectUri.value = res.redirect_uri ?? null;

    if (typeof window !== 'undefined') {
      oauthWaiting.value = true;
      // F14: noopener=yes —— 弹窗不再持有 opener 引用，杜绝 tabnabbing；
      // 授权结果回传走服务端 pending 轮询（下方 45s）与剪贴板捕获，不再依赖
      // 跨源 postMessage 通道（已移除）。
      window.addEventListener('focus', handleWindowFocus);

      const width = 600;
      const height = 720;
      const left = window.screenX + (window.outerWidth - width) / 2;
      const top = window.screenY + (window.outerHeight - height) / 2;
      oauthPopupRef.value = window.open(
        res.auth_url,
        'google_oauth_popup',
        `width=${width},height=${height},left=${left},top=${top},status=no,toolbar=no,menubar=no,noopener=yes`
      );


      // 双重保障：开启轻量轮询 (最长 45s)
      let attempts = 0;
      if (pollTimer) clearInterval(pollTimer);
      pollTimer = setInterval(async () => {
        attempts++;
        if (attempts > 45 || !oauthWaiting.value) {
          cleanupOAuthSession();
          return;
        }
        try {
          if (oauthState.value) {
            const pending = await getAntigravityPending(oauthState.value);
            if (pending.ready) {
              if (pending.code) {
                antigravityForm.value.code_or_url = pending.code;
                showToast('已检测到授权完成，正在自动换票...');
                void handleAuthorizeAntigravity();
              } else if (pending.error) {
                providerFormError.value = `Google 授权失败: ${pending.error}`;
                cleanupOAuthSession();
              }
            }
          }
        } catch {
          // ignore network hiccups while polling
        }
      }, 1000);
    }
  } catch (err: unknown) {
    providerFormError.value = `获取授权链接失败: ${err instanceof Error ? err.message : String(err)}`;
  } finally {
    fetchingAuthUrl.value = false;
  }
}

async function copyAuthUrl() {
  if (!antigravityAuthUrl.value) return;
  try {
    if (typeof navigator !== 'undefined' && navigator.clipboard) {
      await navigator.clipboard.writeText(antigravityAuthUrl.value);
      authUrlCopied.value = true;
      setTimeout(() => {
        authUrlCopied.value = false;
      }, 2000);
    }
  } catch {
    // ignore
  }
}

function openAddProvider() {
  newProviderMode.value = 'standard';
  reauthorizeTarget.value = null;
  newProviderForm.value = {
    name: '',
    base_url: 'https://tokens.ponyjob.top/v1',
    default_model: '',
    strategy: 'priority',
    billing_mode: 'metered',
    input_price: 0,
    cached_price: 0,
    output_price: 0,
  };
  newProviderProtocols.value = ['chat'];
  newProviderCustomUrls.value = { chat: '', messages: '', responses: '' };
  const agKeys = keys.value.filter((k) => k.provider === 'antigravity');
  const nextPriority = agKeys.length > 0 ? Math.max(...agKeys.map((k) => k.priority || 0)) + 1 : 1;
  antigravityForm.value = {
    provider: 'antigravity',
    id: '',
    code_or_url: '',
    priority: nextPriority,
    weight: 10,
  };
  antigravityAuthUrl.value = '';
  authUrlCopied.value = false;
  showAgAdvanced.value = false;
  providerFormError.value = null;
  cleanupOAuthSession();
  isAddingProvider.value = true;
}

function cancelAddProvider() {
  cleanupOAuthSession();
  reauthorizeTarget.value = null;
  isAddingProvider.value = false;
  providerFormError.value = null;
}

async function handleSaveProvider() {
  if (!adminWriteEnabled.value) return;
  const name = newProviderForm.value.name.trim();
  const url = newProviderForm.value.base_url.trim() || 'https://tokens.ponyjob.top/v1';
  if (!name) {
    providerFormError.value = '请输入服务商标识';
    return;
  }
  if (!url || (!url.startsWith('http://') && !url.startsWith('https://'))) {
    providerFormError.value = 'Base URL 格式无效（必须以 http:// 或 https:// 开头）';
    return;
  }

  providerSubmitting.value = true;
  providerFormError.value = null;
  try {
    // 多选持久化（与 ProviderCard.handleSaveProtocols 同规则）：选中的协议若
    // 未填专属 URL，用 base_url 回填做显式声明，否则纯胶囊选中不落盘。
    await saveProvider({
      ...newProviderForm.value,
      name,
      base_url: url,
      default_protocol: newProviderProtocols.value[0] || 'chat',
      chat_url: newProviderProtocols.value.includes('chat') ? (newProviderCustomUrls.value.chat.trim() || url) : null,
      messages_url: newProviderProtocols.value.includes('messages') ? (newProviderCustomUrls.value.messages.trim() || url) : null,
      responses_url: newProviderProtocols.value.includes('responses') ? (newProviderCustomUrls.value.responses.trim() || url) : null,
    });
    isAddingProvider.value = false;
  } catch (err: unknown) {
    providerFormError.value = err instanceof Error ? err.message : String(err);
  } finally {
    providerSubmitting.value = false;
  }
}

async function handleAuthorizeAntigravity() {
  if (!adminWriteEnabled.value) return;
  const codeOrUrl = antigravityForm.value.code_or_url.trim();
  if (!codeOrUrl) {
    providerFormError.value = '请输入重定向 URL 或 Code';
    return;
  }

  providerSubmitting.value = true;
  providerFormError.value = null;
  try {
    // 不发送 redirect_uri：服务端优先采用粘贴 URL 中的 redirect_uri（Google
    // 绑定 code 的那个），无粘贴 URL 时回落到回环默认端口。
    await authorizeAntigravity({
      code_or_url: codeOrUrl,
      provider: antigravityForm.value.provider.trim() || 'antigravity',
      id: antigravityForm.value.id.trim() || undefined,
      priority: antigravityForm.value.priority,
      weight: antigravityForm.value.weight,
      state: oauthState.value || undefined,
    });
    const wasReauthorize = reauthorizeTarget.value !== null;
    cleanupOAuthSession();
    isAddingProvider.value = false;
    reauthorizeTarget.value = null;
    showToast(wasReauthorize ? `账号 ${antigravityForm.value.id.trim()} 已重新授权并恢复可用` : `Google Antigravity 账号已成功接入`);
  } catch (err: unknown) {
    providerFormError.value = err instanceof Error ? err.message : String(err);
  } finally {
    providerSubmitting.value = false;
  }
}

async function handleAuthorizeAntigravityKey(payload: {
  code_or_url: string;
  provider?: string | null;
  id?: string | null;
  priority?: number;
  weight?: number;
}) {
  if (!adminWriteEnabled.value) return;
  await authorizeAntigravity(payload);
}

async function handleOpenAntigravityForProvider(providerName: string) {
  openAddProvider();
  await switchToAntigravityMode();
  antigravityForm.value.provider = providerName;
}

/** 重新授权已禁用的 Antigravity 账号：打开 OAuth 表单并锁定目标 Key ID */
async function handleReauthorizeAntigravity(providerName: string, keyId: string) {
  if (!adminWriteEnabled.value) return;
  openAddProvider();
  await switchToAntigravityMode();
  const existing = keys.value.find((k) => k.id === keyId && k.provider === providerName);
  antigravityForm.value = {
    provider: providerName,
    id: keyId,
    code_or_url: '',
    priority: existing?.priority ?? 1,
    weight: existing?.weight ?? 10,
  };
  reauthorizeTarget.value = { provider: providerName, keyId };
  showAgAdvanced.value = true;
  showToast(`正在重新授权已禁用账号 ${keyId}，授权完成后将自动恢复可用`);
}

async function handleRefresh() {
  clearConflict();
  await fetchAll().catch(() => {});
}

// 冷却到期刷新：无自动轮询，仅在本地倒计时归零时单次对齐后端（30s 防抖，
// 避免多 provider 计时器惊群；页面静置不产生任何请求，降低上游风控面）。
let lastCooldownSyncAt = 0;

function canManualSync(): boolean {
  if (typeof document !== 'undefined' && document.visibilityState === 'hidden') {
    return false;
  }
  // 用户正在新建服务商或执行批量拨测时，暂缓冷却对齐，避免打断表单/探测
  if (isAddingProvider.value || batchTesting.value.running) {
    return false;
  }
  return true;
}

function handleCooldownExpired() {
  if (!canManualSync()) return;
  const now = Date.now();
  if (now - lastCooldownSyncAt < 30000) return;
  lastCooldownSyncAt = now;
  void refreshSilent();
}

onMounted(() => {
  // 无周期轮询：状态同步仅由用户手动刷新、写操作后 fetchAll、冷却到期单次对齐触发。
});

onUnmounted(() => {
  cleanupOAuthSession();
});
</script>

<template>
  <div class="min-h-screen bg-transparent text-[var(--text-primary)] pb-16">
    <NavBar />

    <PageShell>
      <!-- 只读模式安全警示胶囊 -->
      <div
        v-if="!adminWriteEnabled"
        class="flex items-center gap-2.5 px-4 py-3 bg-[var(--status-warning-bg)] border border-[var(--status-warning-border)] rounded-xl mb-6 text-sm text-[var(--status-warning-fg)]"
        data-testid="readonly-banner"
      >
        <Icons name="lock" size="16" class="text-[var(--status-warning-dot)] shrink-0" />
        <div class="flex-1">
          <strong class="font-semibold">只读治理模式：</strong>
          当前网关服务端未启用写权限（<code>admin_write_enabled=false</code>）。所有新增、修改与删除已被安全锁定。
        </div>
      </div>

      <!-- 页面头部：统一使用 UiPageHeader -->
      <UiPageHeader
        title="模型管理"
        description="统一管理模型提供商、挂载模型字典、密钥池与 Auto 智能路由顺序"
      >
        <template #badge>
          <UiBadge variant="secondary" class="font-mono text-[13px] font-semibold" data-testid="config-version-val">
            v{{ configVersion }}
          </UiBadge>
        </template>
        <template #actions>
          <!-- 刷新数据 -->
          <UiTooltip content="刷新远端配置">
            <UiButton
              variant="outline"
              size="sm"
              :disabled="loading"
              data-testid="refresh-all-btn"
              @click="handleRefresh"
            >
              <Icons name="refresh" size="14" :class="loading ? 'animate-spin' : ''" />
              {{ loading ? '刷新中' : '刷新' }}
            </UiButton>
          </UiTooltip>

          <!-- 新建服务商 (纯行内平滑展开，无抽屉) -->
          <UiButton
            size="sm"
            :disabled="!adminWriteEnabled || isAddingProvider"
            data-testid="add-provider-btn"
            @click="openAddProvider"
          >
            <Icons name="plus" size="14" />
            服务商
          </UiButton>
        </template>
      </UiPageHeader>

      <!-- 拨测进度条 -->
      <div
        v-if="batchTesting.running"
        role="progressbar"
        :aria-valuenow="Math.round((batchTesting.current / Math.max(1, batchTesting.total)) * 100)"
        aria-valuemin="0"
        aria-valuemax="100"
        aria-label="批量密钥拨测进度"
        class="h-1.5 w-full bg-[var(--surface-track)] rounded-full mb-6 overflow-hidden"
      >
        <div
          class="h-full bg-[var(--accent-primary)] transition-[width] duration-[var(--dur-smooth)] ease-[var(--ease-out-expo)]"
          :style="{ width: `${(batchTesting.current / Math.max(1, batchTesting.total)) * 100}%` }"
        />
      </div>

      <!-- 错误提示横幅 -->
      <div v-if="error" class="flex items-center justify-between p-4 mb-6 bg-[var(--status-danger-bg)] border border-[var(--status-danger-border)] rounded-xl text-sm text-[var(--status-danger-fg)]">
        <span>配置获取失败: {{ error }}</span>
        <UiButton variant="ghost" size="sm" class="text-[var(--status-danger-fg)] hover:bg-[var(--status-danger-bg)] text-[13px]" @click="handleRefresh">
          重试
        </UiButton>
      </div>

      <!-- 行内平滑展开：新建服务商表单 (替代原有抽屉) -->
      <UiCollapsible :open="isAddingProvider">
        <div class="swiss-card p-6 mb-6">
          <div class="flex items-center justify-between mb-4">
            <span class="font-bold text-lg text-[var(--text-primary)] flex items-center gap-2">
              <Icons name="server" size="20" class="text-[var(--text-primary)]" />
              新建服务商
            </span>
            <button type="button" aria-label="关闭新建服务商表单" class="min-h-7 min-w-7 inline-flex items-center justify-center rounded-lg text-[var(--text-muted)] hover:text-[var(--text-primary)] hover:bg-[var(--surface-hover)] transition-colors cursor-pointer" @click="cancelAddProvider">
              <Icons name="cross" size="16" />
            </button>
          </div>

          <div v-if="providerFormError" class="p-3 mb-4 bg-[var(--status-danger-bg)] border border-[var(--status-danger-border)] text-[var(--status-danger-fg)] rounded-lg text-sm font-medium">
            {{ providerFormError }}
          </div>

          <!-- 服务商类型切换 -->
          <div class="segment-track inline-flex items-center gap-1 w-fit mb-5">
            <button
              type="button"
              class="px-3.5 py-1.5 text-[13px] font-medium rounded-md transition-[color,background-color,border-color,box-shadow,transform,opacity] cursor-pointer"
              :class="newProviderMode === 'standard' ? 'bg-[var(--surface-elevated)] text-[var(--text-primary)] shadow-[var(--shadow-nav-pill)] ring-1 ring-[var(--border-subtle)] font-semibold' : 'text-[var(--text-secondary)] hover:text-[var(--text-primary)] hover:bg-[var(--surface-hover)]'"
              data-testid="mode-standard-btn"
              @click="newProviderMode = 'standard'"
            >
              通用服务商 (OpenAI / Claude 兼容)
            </button>
            <button
              type="button"
              class="inline-flex items-center gap-1.5 px-3.5 py-1.5 text-[13px] font-medium rounded-md transition-[color,background-color,border-color,box-shadow,transform,opacity] cursor-pointer"
              :class="newProviderMode === 'antigravity' ? 'bg-[var(--surface-elevated)] text-[var(--text-primary)] shadow-[var(--shadow-nav-pill)] ring-1 ring-[var(--border-subtle)] font-semibold' : 'text-[var(--text-secondary)] hover:text-[var(--text-primary)] hover:bg-[var(--surface-hover)]'"
              data-testid="mode-antigravity-btn"
              @click="switchToAntigravityMode"
            >
              <Icons name="zap" size="14" class="text-[var(--accent-primary)]" />
              Google Antigravity (内置协议与 OAuth2 授权)
            </button>
          </div>

          <!-- 通用服务商表单 -->
          <form v-if="newProviderMode === 'standard'" class="space-y-4" @submit.prevent="handleSaveProvider">
            <div class="grid grid-cols-1 sm:grid-cols-3 gap-3.5">
              <div>
                <label class="block text-[13px] font-medium text-[var(--text-secondary)] mb-1.5">服务商标识 *</label>
                <input
                  v-model="newProviderForm.name"
                  type="text"
                  placeholder="例如: openai / deepseek"
                  required
                  class="w-full bg-[var(--surface-inset)] border border-[var(--border-control)] rounded-lg px-3.5 py-2 text-sm text-[var(--text-primary)] focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500 focus:bg-[var(--surface-elevated)]"
                  data-testid="provider-name-input"
                />
              </div>

              <div class="sm:col-span-2">
                <label class="block text-[13px] font-medium text-[var(--text-secondary)] mb-1.5">Base URL *</label>
                <input
                  v-model="newProviderForm.base_url"
                  type="url"
                  placeholder="https://tokens.ponyjob.top/v1"
                  required
                  class="w-full bg-[var(--surface-inset)] border border-[var(--border-control)] rounded-lg px-3.5 py-2 text-sm text-[var(--text-primary)] focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500 focus:bg-[var(--surface-elevated)]"
                  data-testid="provider-base-url-input"
                />
              </div>
            </div>

            <div class="grid grid-cols-1 sm:grid-cols-2 gap-3.5">
              <div>
                <label class="block text-[13px] font-medium text-[var(--text-secondary)] mb-1.5">默认模型</label>
                <input
                  v-model="newProviderForm.default_model"
                  type="text"
                  placeholder="gpt-4o"
                  class="w-full bg-[var(--surface-inset)] border border-[var(--border-control)] rounded-lg px-3.5 py-2 text-sm text-[var(--text-primary)] focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500 focus:bg-[var(--surface-elevated)]"
                  data-testid="provider-default-model-input"
                />
              </div>

              <div>
                <label class="block text-[13px] font-medium text-[var(--text-secondary)] mb-1.5">路由调度算法</label>
                <select
                  v-model="newProviderForm.strategy"
                  class="w-full bg-[var(--surface-inset)] border border-[var(--border-control)] rounded-lg px-3.5 py-2 text-sm text-[var(--text-primary)] focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500 focus:bg-[var(--surface-elevated)]"
                >
                  <option value="priority">主备优先级 (Priority)</option>
                  <option value="round_robin">轮询 (Round Robin)</option>
                  <option value="weighted_round_robin">加权轮询 (Weighted)</option>
                </select>
              </div>
            </div>

            <!-- 计费模式：后端仅接受 metered | plan | free -->
            <div>
              <label class="block text-[13px] font-medium text-[var(--text-secondary)] mb-1.5">计费模式</label>
              <select
                v-model="newProviderForm.billing_mode"
                class="w-full bg-[var(--surface-inset)] border border-[var(--border-control)] rounded-lg px-3.5 py-2 text-sm text-[var(--text-primary)] focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500 focus:bg-[var(--surface-elevated)]"
                data-testid="provider-billing-mode-select"
              >
                <option value="metered">按量计费 (metered)</option>
                <option value="plan">套餐订阅 (plan)</option>
                <option value="free">免费额度 (free)</option>
              </select>
            </div>

            <!-- 支持模型协议选择器 (非下拉胶囊药丸) -->
            <div>
              <label class="block text-[13px] font-medium text-[var(--text-secondary)] mb-2">支持模型协议</label>
              <div class="flex flex-wrap gap-2">
                <button
                  v-for="proto in [
                    { id: 'chat', label: 'OpenAI Chat' },
                    { id: 'messages', label: 'Anthropic Messages' },
                    { id: 'responses', label: 'OpenAI Responses' },
                  ]"
                  :key="proto.id"
                  type="button"
                  class="inline-flex items-center gap-1.5 px-3 py-1.5 rounded-lg text-[13px] font-medium transition-[color,background-color,border-color,box-shadow,transform,opacity] border select-none cursor-pointer"
                  :class="newProviderProtocols.includes(proto.id)
                    ? 'bg-[var(--brand-50)] text-[var(--brand-700)] border-[var(--brand-200)] font-semibold'
                    : 'bg-[var(--surface-inset)] text-[var(--text-secondary)] border-[var(--border-subtle)] hover:bg-[var(--surface-hover)]'"
                  @click="
                    newProviderProtocols.includes(proto.id)
                      ? (newProviderProtocols.length > 1 && newProviderProtocols.splice(newProviderProtocols.indexOf(proto.id), 1))
                      : newProviderProtocols.push(proto.id)
                  "
                >
                  <span
                    class="w-2 h-2 rounded-full"
                    :class="newProviderProtocols.includes(proto.id) ? 'bg-[var(--accent-primary)]' : 'bg-[var(--surface-track)]'"
                  />
                  {{ proto.label }}
                </button>
              </div>
            </div>

            <div class="flex items-center justify-end gap-2 pt-3 border-t border-[var(--border-row)]">
              <UiButton variant="ghost" size="sm" @click="cancelAddProvider">
                取消
              </UiButton>
              <UiButton
                type="submit"
                size="sm"
                :disabled="providerSubmitting || !adminWriteEnabled"
                data-testid="submit-provider-btn"
              >
                {{ providerSubmitting ? '保存中...' : '确认创建' }}
              </UiButton>
            </div>
          </form>

          <!-- Google Antigravity OAuth 专属表单 -->
          <form v-else class="space-y-4" @submit.prevent="handleAuthorizeAntigravity">
            <!-- 重新授权横幅：明确告知当前流程是恢复已禁用账号而非新建 -->
            <div
              v-if="reauthorizeTarget"
              class="flex items-center gap-2.5 px-3.5 py-2.5 bg-[var(--status-warning-bg)] border border-[var(--status-warning-border)] rounded-lg text-[13px] text-[var(--status-warning-fg)]"
              data-testid="reauthorize-banner"
            >
              <Icons name="repeat" size="15" class="text-[var(--status-warning-dot)] shrink-0" />
              <div class="flex-1">
                <strong class="font-semibold">重新授权已禁用账号：</strong>
                <span class="font-mono">{{ reauthorizeTarget.keyId }}</span>
                <span class="text-[var(--status-warning-fg)]/85"> — 授权完成后将替换失效凭据并自动解除禁用、恢复调度。</span>
              </div>
            </div>
            <!-- 极简本地代理状态检测：无背景无边框无注释，仅显示状态与重新探测 -->
            <div
              class="flex items-center justify-between text-[13px] py-1"
              data-testid="proxy-status-capsule"
            >
              <div class="flex items-center gap-2">
                <span class="relative flex h-2 w-2">
                  <span
                    class="animate-ping absolute inline-flex h-full w-full rounded-full opacity-75"
                    :class="proxyStatus?.available ? 'bg-[var(--status-success-dot)]' : 'bg-[var(--status-warning-dot)]'"
                  ></span>
                  <span
                    class="relative inline-flex rounded-full h-2 w-2"
                    :class="proxyStatus?.available ? 'bg-[var(--status-success-dot)]' : 'bg-[var(--accent-primary)]'"
                  ></span>
                </span>
                <span class="font-medium text-[var(--text-secondary)]">代理状态</span>
                <span v-if="proxyStatus?.latency_ms" class="text-xs px-1.5 py-0.5 rounded bg-[var(--status-success-bg)] text-[var(--status-success-fg)] border border-[var(--status-success-border)] font-mono">
                  {{ proxyStatus.latency_ms }}ms
                </span>
              </div>
              <UiButton
                type="button"
                size="sm"
                variant="ghost"
                :disabled="probingProxy"
                class="text-[12px] h-7 px-2 text-[var(--text-secondary)] hover:text-[var(--text-primary)]"
                data-testid="probe-proxy-btn"
                @click="probeProxy"
              >
                <Icons name="refresh" size="12" :class="{ 'animate-spin': probingProxy }" />
                {{ probingProxy ? '探测中' : '重新探测' }}
              </UiButton>
            </div>

            <div class="grid grid-cols-1 sm:grid-cols-3 gap-3.5">
              <div>
                <label class="block text-[13px] font-medium text-[var(--text-secondary)] mb-1.5">服务商标识 *</label>
                <input
                  v-model="antigravityForm.provider"
                  type="text"
                  placeholder="antigravity"
                  required
                  class="w-full bg-[var(--surface-inset)] border border-[var(--border-control)] rounded-lg px-3.5 py-2 text-sm text-[var(--text-primary)] focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500 focus:bg-[var(--surface-elevated)]"
                  data-testid="ag-provider-input"
                />
              </div>

              <div class="sm:col-span-2">
                <label class="block text-[13px] font-medium text-[var(--text-secondary)] mb-1.5">Base URL (官方反代端点)</label>
                <input
                  value="https://daily-cloudcode-pa.googleapis.com"
                  type="text"
                  disabled
                  class="w-full bg-[var(--surface-subtle)] border border-[var(--border-subtle)] rounded-lg px-3.5 py-2 text-sm text-[var(--text-muted)] cursor-not-allowed"
                />
              </div>
            </div>

            <!-- OAuth 2.0 授权引导步骤 -->
            <div class="surface-inset rounded-xl p-4.5 space-y-3.5">
              <div class="flex items-center justify-between">
                <span class="text-[14px] font-semibold text-[var(--text-primary)] flex items-center gap-2">
                  <span class="flex items-center justify-center w-5 h-5 rounded-full bg-[var(--action-primary-bg)] text-[var(--action-primary-fg)] text-xs font-bold">1</span>
                  前往 Google 授权
                </span>
                <div class="flex items-center gap-2">
                  <UiButton
                    type="button"
                    size="sm"
                    :disabled="fetchingAuthUrl"
                    class="bg-[var(--accent-secondary)] hover:opacity-90 text-white font-medium"
                    data-testid="ag-fetch-url-btn"
                    @click="fetchAndOpenAuthUrl"
                  >
                    <Icons name="external" size="14" />
                    {{ fetchingAuthUrl ? '生成中...' : '前往 Google 授权' }}
                  </UiButton>
                  <UiButton
                    v-if="antigravityAuthUrl"
                    type="button"
                    size="sm"
                    variant="ghost"
                    data-testid="ag-copy-url-btn"
                    @click="copyAuthUrl"
                  >
                    <Icons name="copy" size="14" />
                    {{ authUrlCopied ? '已复制！' : '复制授权链接' }}
                  </UiButton>
                </div>
              </div>

              <!-- 自动授权监听动态状态条 -->
              <div
                v-if="oauthWaiting"
                class="flex items-center justify-between p-3 bg-[var(--status-success-bg)] border border-[var(--status-success-border)] rounded-lg text-[13px] text-[var(--status-success-fg)] animate-pulse"
                data-testid="ag-waiting-indicator"
              >
                <div class="flex items-center gap-2">
                  <Icons name="refresh" size="14" class="animate-spin text-[var(--status-success-dot)]" />
                  <span>已打开授权弹窗，等待 Google 回调。若本机没有监听该回环端口，请从地址栏复制完整链接粘贴到下方输入框。</span>
                </div>
                <button
                  type="button"
                  class="text-xs text-[var(--status-success-fg)] hover:opacity-80 underline cursor-pointer font-medium"
                  @click="cleanupOAuthSession"
                >
                  取消自动等待
                </button>
              </div>

              <!-- 自动生成的授权链接（多行展示，完全展现，只读禁止编辑） -->
              <div v-if="antigravityAuthUrl" class="space-y-1">
                <label class="block text-xs text-[var(--text-muted)] font-medium">授权链接 (系统自动生成)</label>
                <textarea
                  :value="antigravityAuthUrl"
                  readonly
                  rows="3"
                  class="w-full text-xs text-[var(--text-secondary)] bg-[var(--surface-elevated)] p-2.5 rounded-lg border border-[var(--border-subtle)] font-mono break-all select-all resize-none focus:outline-none cursor-default"
                ></textarea>
              </div>

              <div class="space-y-1.5 pt-1">
                <div class="text-[14px] font-semibold text-[var(--text-primary)] flex items-center gap-2">
                  <span class="flex items-center justify-center w-5 h-5 rounded-full bg-[var(--action-primary-bg)] text-[var(--action-primary-fg)] text-xs font-bold">2</span>
                  重定向 URL 或 Code *
                </div>
                <p class="text-[13px] text-[var(--text-muted)] leading-relaxed">
                  Google 仅接受本机回环回调，授权完成后浏览器会跳到本机回环地址（默认 <code>http://localhost:51121/oauth2callback</code>，以授权链接中的 <code>redirect_uri</code> 为准）。
                  若本机无监听服务导致页面打不开，请从浏览器地址栏复制完整重定向链接（以 <code>/oauth2callback</code> 结尾并带有参数）或授权码（<code>code=</code> 后的凭证）粘贴至下方输入框，点击“确认授权”。
                </p>
                <input
                  v-model="antigravityForm.code_or_url"
                  type="text"
                  placeholder="例如: http://localhost:51121/oauth2callback?code=4/0A... 或纯 Code"
                  required
                  class="w-full bg-[var(--surface-elevated)] border border-[var(--border-control)] rounded-lg px-3.5 py-2 text-sm text-[var(--text-primary)] focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                  data-testid="ag-code-input"
                />
              </div>

              <div class="pt-1">
                <button
                  type="button"
                  class="text-[13px] font-semibold text-[var(--text-secondary)] hover:text-[var(--text-primary)] inline-flex items-center gap-1.5 cursor-pointer py-0.5 select-none"
                  @click="showAgAdvanced = !showAgAdvanced"
                >
                  <Icons :name="showAgAdvanced ? 'chevron-down' : 'chevron-right'" size="13" />
                  高级选项 (自定义 Key ID 与调度权重)
                </button>

                <UiCollapsible :open="showAgAdvanced">
                  <div class="grid grid-cols-1 sm:grid-cols-3 gap-3 pt-2 p-3.5 bg-[var(--surface-elevated)] rounded-lg border border-[var(--border-subtle)] mt-2">
                    <div>
                      <label class="block text-xs text-[var(--text-secondary)] mb-1 font-medium">Key 标识 (选填)</label>
                      <input
                        v-model="antigravityForm.id"
                        type="text"
                        :disabled="reauthorizeTarget !== null"
                        placeholder="留空自动以 Google 邮箱命名"
                        :class="reauthorizeTarget !== null
                          ? 'w-full bg-[var(--surface-subtle)] border border-[var(--border-subtle)] rounded-lg px-3 py-1.5 text-sm text-[var(--text-muted)] cursor-not-allowed'
                          : 'w-full bg-[var(--surface-inset)] border border-[var(--border-control)] rounded-lg px-3 py-1.5 text-sm text-[var(--text-primary)]'"
                        data-testid="ag-custom-id-input"
                      />
                    </div>
                    <div>
                      <label class="block text-xs text-[var(--text-secondary)] mb-1 font-medium">优先级</label>
                      <input
                        v-model.number="antigravityForm.priority"
                        type="number"
                        min="0"
                        class="w-full bg-[var(--surface-inset)] border border-[var(--border-control)] rounded-lg px-3 py-1.5 text-sm text-[var(--text-primary)]"
                        data-testid="ag-priority-input"
                      />
                    </div>
                    <div>
                      <label class="block text-xs text-[var(--text-secondary)] mb-1 font-medium">权重</label>
                      <input
                        v-model.number="antigravityForm.weight"
                        type="number"
                        min="1"
                        class="w-full bg-[var(--surface-inset)] border border-[var(--border-control)] rounded-lg px-3 py-1.5 text-sm text-[var(--text-primary)]"
                        data-testid="ag-weight-input"
                      />
                    </div>
                  </div>
                </UiCollapsible>
              </div>
            </div>

            <div class="flex items-center justify-end gap-2 pt-3 border-t border-[var(--border-row)]">
              <UiButton variant="ghost" size="sm" @click="cancelAddProvider">
                取消
              </UiButton>
              <UiButton
                type="submit"
                size="sm"
                :disabled="providerSubmitting || !adminWriteEnabled"
                data-testid="submit-ag-provider-btn"
              >
                {{ providerSubmitting ? '正在授权...' : '确认授权' }}
              </UiButton>
            </div>
          </form>
        </div>
      </UiCollapsible>

      <!-- L1 非对称 Bento 态势条（3 + 3 + 2 + 4 比例，克制矿物鼠尾草绿 + 精致线性图标） -->
      <div
        v-if="!showSkeleton && !error"
        class="grid grid-cols-2 lg:grid-cols-12 gap-3.5 mb-6"
        data-testid="hotspot-summary-strip"
      >
        <div class="lg:col-span-3 glass-panel px-4.5 py-4 flex items-center justify-between gap-3">
          <div>
            <div class="text-[11.5px] font-medium text-[var(--text-muted)]">服务商节点</div>
            <div class="font-mono text-[22px] font-semibold text-[var(--text-primary)] tabular-nums leading-tight mt-1">
              {{ providers.length }}
            </div>
          </div>
          <div class="w-9 h-9 rounded-xl bg-[var(--surface-inset)] border border-[var(--border-subtle)] text-[var(--text-secondary)] flex items-center justify-center shrink-0">
            <Icons name="globe" size="17" />
          </div>
        </div>

        <div class="lg:col-span-3 glass-panel px-4.5 py-4 flex items-center justify-between gap-3">
          <div>
            <div class="text-[11.5px] font-medium text-[var(--text-muted)]">可用密钥池</div>
            <div
              class="font-mono text-[22px] font-semibold tabular-nums leading-tight mt-1"
              :class="alertKeysTotal > 0 ? 'text-[var(--status-warning-fg)]' : 'text-[var(--text-primary)]'"
            >
              {{ activeKeysTotal }}<span class="text-xs font-normal text-[var(--text-muted)] ml-0.5">/{{ keys.length }}</span>
            </div>
          </div>
          <div
            class="w-9 h-9 rounded-xl border flex items-center justify-center shrink-0"
            :class="alertKeysTotal > 0
              ? 'bg-[var(--status-warning-bg)] text-[var(--status-warning-fg)] border-[var(--status-warning-border)]'
              : 'bg-[var(--status-success-bg)] text-[var(--status-success-fg)] border-[var(--status-success-border)]'"
          >
            <Icons name="key" size="17" />
          </div>
        </div>

        <div class="lg:col-span-2 glass-panel px-4.5 py-4 flex items-center justify-between gap-3">
          <div>
            <div class="text-[11.5px] font-medium text-[var(--text-muted)]">挂载模型</div>
            <div class="font-mono text-[22px] font-semibold text-[var(--text-primary)] tabular-nums leading-tight mt-1">
              {{ models.length }}
            </div>
          </div>
          <div class="w-9 h-9 rounded-xl bg-[var(--surface-inset)] border border-[var(--border-subtle)] text-[var(--text-secondary)] flex items-center justify-center shrink-0">
            <Icons name="layers" size="17" />
          </div>
        </div>

        <div class="lg:col-span-4 glass-panel px-4.5 py-4 flex items-center justify-between gap-3">
          <div>
            <div class="text-[11.5px] font-medium text-[var(--text-muted)]">运行态势</div>
            <div class="flex items-center gap-2 mt-1.5">
              <span
                class="inline-flex items-center gap-1.5 px-2.5 py-0.5 rounded-full text-[12px] font-medium border"
                :class="alertKeysTotal > 0
                  ? 'bg-[var(--brand-50)] text-[var(--brand-700)] border-[var(--brand-100)]'
                  : 'bg-[var(--status-success-bg)] text-[var(--status-success-fg)] border-[var(--status-success-border)]'"
              >
                <span
                  class="w-1.5 h-1.5 rounded-full"
                  :class="alertKeysTotal > 0 ? 'bg-[var(--accent-primary)]' : 'bg-[var(--status-success-dot)]'"
                />
                {{ alertKeysTotal > 0 ? `${alertKeysTotal} 密钥异常` : '全部健康' }}
              </span>
            </div>
          </div>
          <button
            v-if="alertKeysTotal > 0 && currentTab === 'providers'"
            type="button"
            class="px-2.5 py-1.5 rounded-xl text-[12px] font-medium transition-colors cursor-pointer shrink-0"
            :class="showOnlyAlertProviders
              ? 'bg-[var(--accent-primary)] text-white'
              : 'bg-[var(--brand-50)] text-[var(--brand-700)] hover:bg-[var(--brand-100)]'"
            :aria-pressed="showOnlyAlertProviders"
            data-testid="filter-alerts-btn"
            @click="showOnlyAlertProviders = !showOnlyAlertProviders"
          >
            {{ showOnlyAlertProviders ? '显示全部' : '仅看异常' }}
          </button>
        </div>
      </div>

      <!-- 视图与导航微标签 (液态玻璃分段胶囊) -->
      <div class="inline-flex items-center gap-1 p-1 rounded-2xl bg-[var(--surface-segment-track)] border border-[var(--border-subtle)] mb-6 overflow-x-auto max-w-full">
        <button
          type="button"
          class="px-4 py-1.5 text-[13.5px] font-medium rounded-xl transition-[color,background-color,box-shadow] cursor-pointer whitespace-nowrap"
          :class="currentTab === 'providers'
            ? 'bg-[var(--surface-elevated)] shadow-[var(--shadow-nav-pill)] text-[var(--text-primary)] font-semibold ring-1 ring-[var(--border-subtle)]'
            : 'text-[var(--text-secondary)] hover:text-[var(--text-primary)]'"
          data-testid="tab-providers"
          @click="currentTab = 'providers'"
        >
          全部服务商 ({{ providers.length }})
        </button>

        <button
          type="button"
          class="px-4 py-1.5 text-[13.5px] font-medium rounded-xl transition-[color,background-color,box-shadow] cursor-pointer whitespace-nowrap"
          :class="currentTab === 'strategy'
            ? 'bg-[var(--surface-elevated)] shadow-[var(--shadow-nav-pill)] text-[var(--text-primary)] font-semibold ring-1 ring-[var(--border-subtle)]'
            : 'text-[var(--text-secondary)] hover:text-[var(--text-primary)]'"
          data-testid="tab-strategy"
          @click="currentTab = 'strategy'"
        >
          全局策略
        </button>

        <button
          type="button"
          class="px-4 py-1.5 text-[13.5px] font-medium rounded-xl transition-[color,background-color,box-shadow] cursor-pointer whitespace-nowrap"
          :class="currentTab === 'credentials'
            ? 'bg-[var(--surface-elevated)] shadow-[var(--shadow-nav-pill)] text-[var(--text-primary)] font-semibold ring-1 ring-[var(--border-subtle)]'
            : 'text-[var(--text-secondary)] hover:text-[var(--text-primary)]'"
          data-testid="tab-credentials"
          @click="currentTab = 'credentials'"
        >
          网关凭证
        </button>

        <button
          type="button"
          class="px-4 py-1.5 text-[13.5px] font-medium rounded-xl transition-[color,background-color,box-shadow] cursor-pointer whitespace-nowrap"
          :class="currentTab === 'plugins'
            ? 'bg-[var(--surface-elevated)] shadow-[var(--shadow-nav-pill)] text-[var(--text-primary)] font-semibold ring-1 ring-[var(--border-subtle)]'
            : 'text-[var(--text-secondary)] hover:text-[var(--text-primary)]'"
          data-testid="tab-plugins"
          @click="currentTab = 'plugins'"
        >
          插件扩展
        </button>
      </div>

      <!-- 首屏骨架（仅初始加载且无数据时，避免误报空态） -->
      <GovernanceSkeleton v-if="showSkeleton" />

      <!-- 主视图：按服务商一级卡片排列 (三合一架构) -->
      <div v-else-if="currentTab === 'providers'" class="space-y-4 pony-route-enter">
        <div v-if="providers.length === 0" class="text-center py-16 swiss-card">
          <Icons name="globe" size="34" class="text-[var(--text-muted)] mx-auto mb-2.5" />
          <p class="text-base font-semibold text-[var(--text-primary)]">暂无模型服务商</p>
          <p class="text-sm text-[var(--text-secondary)] mt-1 mb-4">点击上方「+ 服务商」按钮即可接入上游 LLM</p>
        </div>

        <template v-else>
          <ProviderCard
            v-for="p in visibleProviders"
            :key="p.name"
            :provider="p"
            :models="models.filter((m) => m.provider ? m.provider === p.name : true)"
            :keys="keys.filter((k) => k.provider === p.name)"
            :on-delete-model="removeModel"
            :on-batch-create="batchCreateModels"
            @notice="showToast"
            :admin-write-enabled="adminWriteEnabled"
            :key-test-results="keyTestResults"
            :testing-key-ids="testingKeyIds"
            @delete-provider="removeProvider"
            @update-provider="editProvider"
            @create-model="async (payload) => { await saveModel(payload); }"
            @update-model="async (name, payload) => { await editModel(name, payload); }"
            @delete-model="removeModel"
            @create-key="addKey"
            @update-key="editKey"
            @delete-key="removeKey"
            @test-single-key="testSingleKey"
            @oauth-antigravity="handleOpenAntigravityForProvider"
            @reauthorize="handleReauthorizeAntigravity"
            @cooldown-expired="handleCooldownExpired"
          />
        </template>
      </div>


      <!-- Strategy Tab：Auto 智能路由候选模型优先级 -->
      <div v-else-if="currentTab === 'strategy'" class="space-y-6 pony-route-enter">
        <StrategySection
          :admin-write-enabled="adminWriteEnabled"
          :auto-models="autoModels"
          :all-models="models"
          @update-auto-models="saveAutoModels"
        />
        <AggregateModelSection
          :admin-write-enabled="adminWriteEnabled"
          :aggregate-models="aggregateModels"
          :all-models="models"
          @update-aggregate-models="saveAggregateModels"
        />
        <SkillInstallCard @notice="showToast" />
      </div>

      <!-- Credentials Tab：网关分级凭证治理 -->
      <div v-else-if="currentTab === 'credentials'" class="space-y-6 pony-route-enter">
        <CredentialsSection
          :admin-write-enabled="adminWriteEnabled"
          :auth-compat="authCompat"
          @notice="showToast"
        />
        <SkillInstallCard @notice="showToast" />
      </div>

      <!-- Plugins Tab：内置与外部 Sidecar 插件治理（懒加载） -->
      <div v-else-if="currentTab === 'plugins'" class="pony-route-enter">
        <PluginsSection
          :admin-write-enabled="adminWriteEnabled"
          @notice="showToast"
        />
      </div>
    </PageShell>

    <!-- 一次性明文密钥展示弹窗 -->
    <KeySecretModal
      :key-result="createdKeyResult"
      @close="clearCreatedKeyResult"
    />

    <!-- 412 并发冲突提示与重载引导 -->
    <ConflictModal
      :show="conflictDetected"
      @refresh="handleRefresh"
      @close="clearConflict"
    />
  </div>
</template>
