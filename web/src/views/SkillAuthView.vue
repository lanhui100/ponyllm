<template>
  <div class="skill-auth-page flex min-h-screen flex-col justify-center py-12 sm:px-6 lg:px-8 bg-transparent relative overflow-hidden">
    <div class="sm:mx-auto sm:w-full sm:max-w-lg relative z-10">
      <div class="flex items-center justify-center gap-2.5 mb-2">
        <BrandLogo :size="40" />
        <span class="font-bold text-xl tracking-tight text-[var(--text-primary)]">PonyLLM</span>
      </div>
      <h2 class="text-center text-xl font-bold tracking-tight text-[var(--text-primary)]">
        Skill 授权确认
      </h2>
      <p class="mt-1.5 text-center text-xs text-[var(--text-secondary)]">
        确认后将签发受限作用域、可随时吊销的临时网关凭证
      </p>
    </div>

    <div class="mt-8 sm:mx-auto sm:w-full sm:max-w-[520px] px-4 sm:px-0 relative z-10">
      <UiCard class="p-6 sm:p-8">
        <div v-if="loading" role="status" aria-busy="true" class="py-8 flex items-center justify-center gap-2 text-xs text-[var(--text-secondary)]">
          <Icons name="refresh" size="14" class="animate-spin motion-reduce:animate-none" aria-hidden="true" />
          <span>正在加载授权请求...</span>
        </div>

        <div v-else-if="error && !sessionInfo" class="space-y-4">
          <div role="alert" class="p-3 rounded-lg bg-[var(--status-danger-bg)] border border-[var(--status-danger-border)] text-xs text-[var(--status-danger-fg)] flex items-start gap-2">
            <Icons name="info" size="14" class="mt-0.5 shrink-0 text-[var(--status-danger-fg)]" aria-hidden="true" />
            <span class="leading-relaxed">{{ error }}</span>
          </div>
          <UiButton variant="secondary" size="lg" class="w-full min-h-11" @click="goDashboard">
            返回控制台
          </UiButton>
        </div>

        <div v-else-if="resultState === 'approved'" class="pony-route-enter text-center py-4 space-y-4">
          <div class="w-12 h-12 rounded-full bg-[var(--status-success-bg)] text-[var(--status-success-fg)] flex items-center justify-center mx-auto border border-[var(--status-success-border)]">
            <Icons name="check" size="22" />
          </div>
          <div>
            <h3 class="text-sm font-semibold text-[var(--text-primary)]">已批准授权</h3>
            <p class="mt-1 text-xs text-[var(--text-secondary)] leading-relaxed">
              Skill「{{ sessionInfo?.skill_name }}」已获得受限凭证（Key ID: <span class="font-mono">{{ issuedKeyId }}</span>），请返回终端继续操作。
            </p>
          </div>
          <UiButton variant="default" size="lg" class="w-full min-h-11" @click="goDashboard">
            返回控制台
          </UiButton>
        </div>

        <div v-else-if="resultState === 'denied'" class="pony-route-enter text-center py-4 space-y-4">
          <div class="w-12 h-12 rounded-full bg-[var(--status-warning-bg)] text-[var(--status-warning-fg)] flex items-center justify-center mx-auto border border-[var(--status-warning-border)]">
            <Icons name="lock" size="20" />
          </div>
          <div>
            <h3 class="text-sm font-semibold text-[var(--text-primary)]">已拒绝授权请求</h3>
            <p class="mt-1 text-xs text-[var(--text-secondary)]">
              未签发任何凭证，Skill 终端将收到拒绝状态。
            </p>
          </div>
          <UiButton variant="secondary" size="lg" class="w-full min-h-11" @click="goDashboard">
            返回控制台
          </UiButton>
        </div>

        <div v-else-if="sessionInfo" class="space-y-5">
          <div class="flex items-center justify-between gap-3 pb-4 border-b border-[var(--border-subtle)]">
            <div>
              <div class="text-xs text-[var(--text-secondary)]">申请方 Skill</div>
              <div class="text-sm font-semibold text-[var(--text-primary)] font-mono mt-0.5">
                {{ sessionInfo.skill_name }}
              </div>
            </div>
            <div class="text-right">
              <div class="text-xs text-[var(--text-secondary)]">凭证有效期</div>
              <div class="text-xs font-medium text-[var(--text-primary)] mt-0.5">
                {{ formatTtl(sessionInfo.ttl_secs) }}
              </div>
            </div>
          </div>

          <div v-if="sessionInfo.status !== 'pending'" class="p-3 rounded-lg bg-[var(--status-warning-bg)] border border-[var(--status-warning-border)] text-xs text-[var(--status-warning-fg)]">
            当前授权会话状态为 <span class="font-mono font-semibold">{{ sessionInfo.status }}</span>，无法重复审批。
          </div>

          <div v-else class="space-y-3">
            <div class="text-xs font-medium text-[var(--text-primary)]">
              请求的最小权限范围（可取消勾选以进一步收窄）：
            </div>
            <div class="space-y-2">
              <label
                v-for="scope in sessionInfo.requested_scopes"
                :key="scope"
                class="flex items-start gap-3 p-3 rounded-lg border border-[var(--border-subtle)] cursor-pointer hover:bg-[var(--surface-hover)] transition-colors"
              >
                <input
                  v-model="selectedScopes"
                  type="checkbox"
                  :value="scope"
                  class="mt-0.5 h-4 w-4 rounded accent-[var(--accent-primary)]"
                  :disabled="submitting"
                />
                <div class="min-w-0">
                  <div class="text-xs font-mono font-semibold text-[var(--text-primary)]">
                    {{ scope }}
                  </div>
                  <div class="text-xs text-[var(--text-secondary)] mt-0.5">
                    {{ scopeLabel(scope) }}
                  </div>
                </div>
              </label>
            </div>

            <p class="text-[11px] text-[var(--text-secondary)] leading-relaxed">
              安全边界：该凭证无法访问用户管理、网关密钥签发、密钥轮换或删除 Provider / 模型等高危操作，且随时可在控制台吊销。
            </p>
          </div>

          <div v-if="error" role="alert" class="p-2.5 rounded-lg bg-[var(--status-danger-bg)] border border-[var(--status-danger-border)] text-xs text-[var(--status-danger-fg)] flex items-start gap-2">
            <Icons name="info" size="14" class="mt-0.5 shrink-0 text-[var(--status-danger-fg)]" aria-hidden="true" />
            <span class="leading-relaxed">{{ error }}</span>
          </div>

          <div v-if="sessionInfo.status === 'pending'" class="flex items-center gap-3 pt-2">
            <UiButton
              variant="secondary"
              size="lg"
              class="flex-1 min-h-11"
              :disabled="submitting"
              @click="handleDeny"
            >
              拒绝
            </UiButton>
            <UiButton
              variant="default"
              size="lg"
              class="flex-1 min-h-11"
              :disabled="submitting || selectedScopes.length === 0"
              @click="handleApprove"
            >
              {{ submitting ? '处理中...' : '批准授权' }}
            </UiButton>
          </div>
          <UiButton v-else variant="secondary" size="lg" class="w-full min-h-11" @click="goDashboard">
            返回控制台
          </UiButton>
        </div>
      </UiCard>
    </div>
  </div>
</template>

<script setup lang="ts">
import { ref, onMounted } from 'vue';
import { useRoute, useRouter } from 'vue-router';
import { useSessionStore } from '../stores/session';
import { bearerValue } from '../lib/alova';
import UiCard from '../components/ui/UiCard.vue';
import UiButton from '../components/ui/UiButton.vue';
import Icons from '../components/ui/Icons.vue';
import BrandLogo from '../components/ui/BrandLogo.vue';

interface SkillAuthSessionView {
  session_id: string;
  skill_name: string;
  requested_scopes: string[];
  approved_scopes: string[];
  ttl_secs: number;
  status: string;
  created_at: number;
  expires_at: number;
  issued_key_id: string | null;
}

const SCOPE_LABELS: Record<string, string> = {
  'aggregate_models:read': '查看聚合模型组配置与模型列表',
  'aggregate_models:write': '管理聚合模型组（添加、排序、移除模型）',
  'providers:read': '查看已配置的 Provider 列表',
  'providers:write': '在网关中添加或更新 Provider',
  'models:read': '查看已配置的模型列表',
  'models:write': '在网关中添加或更新模型',
  'provider_keys:write': '为 Provider 添加上游 API Key',
};

const route = useRoute();
const router = useRouter();
const session = useSessionStore();

const loading = ref(true);
const submitting = ref(false);
const error = ref('');
const sessionInfo = ref<SkillAuthSessionView | null>(null);
const selectedScopes = ref<string[]>([]);
const resultState = ref<'idle' | 'approved' | 'denied'>('idle');
const issuedKeyId = ref('');

function scopeLabel(scope: string): string {
  return SCOPE_LABELS[scope] ?? scope;
}

function formatTtl(secs: number): string {
  if (secs >= 86400) {
    const days = Math.round(secs / 86400);
    return `${days} 天`;
  }
  if (secs >= 3600) {
    const hours = Math.round(secs / 3600);
    return `${hours} 小时`;
  }
  return `${Math.max(1, Math.round(secs / 60))} 分钟`;
}

function authHeaders(): Record<string, string> {
  const headers: Record<string, string> = {
    'Content-Type': 'application/json',
    'X-Requested-With': 'ponyllm-console',
  };
  const token = session.token;
  if (token && token.trim() !== '') {
    headers.Authorization = bearerValue(token);
  }
  return headers;
}

async function fetchSession(): Promise<void> {
  const rawId = route.query.session;
  const sessionId = typeof rawId === 'string' ? rawId.trim() : '';
  if (!sessionId) {
    error.value = '缺少 session 参数，请使用 Skill 生成的完整授权链接访问。';
    loading.value = false;
    return;
  }

  try {
    const resp = await fetch(`/api/skill-auth/sessions/${encodeURIComponent(sessionId)}`, {
      method: 'GET',
      headers: authHeaders(),
      credentials: 'same-origin',
    });
    const data = await resp.json().catch(() => null);
    if (!resp.ok) {
      if (resp.status === 403) {
        error.value = '当前账号无权审批 Skill 授权（仅 admin / super_admin 可审批）。';
      } else if (resp.status === 404 || resp.status === 410) {
        error.value = '授权链接不存在或已过期，请在 Skill 端重新发起授权。';
      } else {
        error.value = data?.error?.message ?? `加载授权会话失败（HTTP ${resp.status}）。`;
      }
      return;
    }
    sessionInfo.value = data as SkillAuthSessionView;
    selectedScopes.value = [...sessionInfo.value.requested_scopes];
  } catch (err) {
    error.value = `网络错误：${(err as Error).message}`;
  } finally {
    loading.value = false;
  }
}

async function handleApprove(): Promise<void> {
  if (!sessionInfo.value || submitting.value) return;
  error.value = '';
  submitting.value = true;
  try {
    const resp = await fetch(
      `/api/skill-auth/sessions/${encodeURIComponent(sessionInfo.value.session_id)}/approve`,
      {
        method: 'POST',
        headers: authHeaders(),
        credentials: 'same-origin',
        body: JSON.stringify({ scopes: selectedScopes.value }),
      },
    );
    const data = await resp.json().catch(() => null);
    if (!resp.ok) {
      error.value = data?.error?.message ?? `批准失败（HTTP ${resp.status}）。`;
      return;
    }
    issuedKeyId.value = data?.key_id ?? '';
    resultState.value = 'approved';
  } catch (err) {
    error.value = `网络错误：${(err as Error).message}`;
  } finally {
    submitting.value = false;
  }
}

async function handleDeny(): Promise<void> {
  if (!sessionInfo.value || submitting.value) return;
  error.value = '';
  submitting.value = true;
  try {
    const resp = await fetch(
      `/api/skill-auth/sessions/${encodeURIComponent(sessionInfo.value.session_id)}/deny`,
      {
        method: 'POST',
        headers: authHeaders(),
        credentials: 'same-origin',
      },
    );
    const data = await resp.json().catch(() => null);
    if (!resp.ok) {
      error.value = data?.error?.message ?? `拒绝失败（HTTP ${resp.status}）。`;
      return;
    }
    resultState.value = 'denied';
  } catch (err) {
    error.value = `网络错误：${(err as Error).message}`;
  } finally {
    submitting.value = false;
  }
}

function goDashboard(): void {
  void router.push('/dashboard');
}

onMounted(() => {
  void fetchSession();
});
</script>
