<script setup lang="ts">
import { computed, ref } from 'vue';
import type {
  GatewayKeyView,
  IssueGatewayKeyPayload,
} from '../../types/admin';
import { useGatewayKeys } from '../../composables/useGatewayKeys';
import UiButton from '../ui/UiButton.vue';
import UiModal from '../ui/UiModal.vue';
import UiInput from '../ui/UiInput.vue';
import UiSelect from '../ui/UiSelect.vue';
import UiBadge from '../ui/UiBadge.vue';
import Icons from '../ui/Icons.vue';

const props = defineProps<{
  adminWriteEnabled: boolean;
  authCompat?: string;
}>();

const emit = defineEmits<{ (e: 'notice', message: string): void }>();

const {
  gatewayKeys,
  configVersion,
  loading,
  error,
  forbidden,
  conflictDetected,
  issuedPlaintext,
  fetchAll,
  issue,
  revoke,
  clearIssued,
  clearConflict,
} = useGatewayKeys({ autoFetch: true });

void configVersion;

const showIssue = ref(false);
const submitting = ref(false);
const formError = ref<string | null>(null);
const form = ref<IssueGatewayKeyPayload>({ id: '', scope: 'inference' });
const revokeTarget = ref<GatewayKeyView | null>(null);
const revoking = ref(false);
const copied = ref(false);

const canRead = computed(() => !forbidden.value);
const canWrite = computed(() => props.adminWriteEnabled && canRead.value);

const scopeBadgeClass: Record<string, string> = {
  admin: 'bg-[var(--brand-50)] text-[var(--accent-primary)] border-[var(--brand-200)]',
  inference: 'bg-[var(--surface-inset)] text-[var(--text-primary)] border-[var(--border-subtle)]',
  readonly: 'bg-[var(--surface-l2)] text-[var(--text-secondary)] border-[var(--border-subtle)]',
};

const scopeLabel: Record<string, string> = {
  admin: '管理员',
  inference: '调用方',
  readonly: '只读',
};

function scopeName(scope: string): string {
  return scopeLabel[scope] ?? scope;
}

function statusOf(k: GatewayKeyView): { label: string; dot: string; cls: string } {
  if (k.expires_at && k.expires_at * 1000 < Date.now()) {
    return {
      label: '已过期',
      dot: 'bg-[var(--status-warning-dot)]',
      cls: 'text-[var(--status-warning-fg)]',
    };
  }
  return {
    label: '生效中',
    dot: 'bg-[var(--status-success-dot)]',
    cls: 'text-[var(--status-success-fg)]',
  };
}

function openIssue() {
  form.value = { id: '', scope: 'inference' };
  formError.value = null;
  showIssue.value = true;
}

async function submitIssue() {
  const id = form.value.id.trim();
  if (!id) {
    formError.value = 'Key ID 不能为空';
    return;
  }
  submitting.value = true;
  formError.value = null;
  try {
    await issue({ id, scope: form.value.scope });
    showIssue.value = false;
    emit('notice', `已签发${scopeName(form.value.scope)}凭证 ${id}`);
  } catch (err: unknown) {
    formError.value = err instanceof Error ? err.message : String(err);
  } finally {
    submitting.value = false;
  }
}

async function confirmRevoke() {
  const target = revokeTarget.value;
  if (!target) return;
  revoking.value = true;
  try {
    await revoke(target.id);
    gatewayKeys.value = gatewayKeys.value.filter((k) => k.id !== target.id);
    emit('notice', `凭证 ${target.id} 已删除（无残留记录）`);
    revokeTarget.value = null;
  } catch (err: unknown) {
    emit('notice', err instanceof Error ? err.message : String(err));
  } finally {
    revoking.value = false;
  }
}

async function copyPlaintext() {
  const value = issuedPlaintext.value?.api_key;
  if (!value) return;
  try {
    await navigator.clipboard.writeText(value);
    copied.value = true;
    setTimeout(() => (copied.value = false), 2000);
  } catch {
    emit('notice', '复制失败，请手动选中复制');
  }
}

function closeSecret() {
  clearIssued();
  copied.value = false;
}
</script>

<template>
  <section class="space-y-5">
    <!-- 统一单层毛玻璃面板：头部 + 鉴权模式提示条 + 凭证列表合而为一 -->
    <div class="swiss-card overflow-hidden">
      <div class="px-6 py-5 flex flex-wrap items-start justify-between gap-4 border-b border-[var(--border-row)]">
        <div class="space-y-1 min-w-0">
          <div class="flex flex-wrap items-center gap-2.5">
            <h3 class="text-[15px] font-semibold text-[var(--text-primary)] tracking-[-0.01em] flex items-center gap-2">
              <Icons name="key" size="16" class="text-[var(--accent-primary)]" />
              网关访问凭证
            </h3>
            <span class="text-xs text-[var(--text-muted)] tabular-nums">
              {{ gatewayKeys.length }} 个
            </span>
          </div>
          <p class="text-xs text-[var(--text-muted)] leading-relaxed">
            支持管理员（全权）、调用方（推理与额度）与只读（仅查看）三级权限，明文仅在签发时展示一次。
          </p>
        </div>

        <div class="flex items-center gap-2 shrink-0">
          <UiButton
            v-if="canWrite"
            variant="ghost"
            size="sm"
            data-testid="credentials-refresh"
            @click="fetchAll()"
          >
            <Icons name="refresh" size="14" :class="loading ? 'animate-spin' : ''" />
            刷新
          </UiButton>
          <UiButton
            v-if="canWrite"
            variant="default"
            size="sm"
            data-testid="credentials-issue"
            @click="openIssue"
          >
            <Icons name="plus" size="14" />
            签发凭证
          </UiButton>
        </div>
      </div>

      <!-- 克制内联鉴权模式提示条（无独立叠层边框） -->
      <div
        class="px-6 py-2.5 flex flex-wrap items-center gap-2 text-xs border-b border-[var(--border-row)]"
        :class="
          authCompat === 'strict'
            ? 'bg-[var(--status-warning-bg)] text-[var(--status-warning-fg)]'
            : 'bg-[var(--surface-inset)] text-[var(--text-secondary)]'
        "
        data-testid="credentials-auth-banner"
      >
        <Icons name="lock" size="13" class="shrink-0 opacity-75" />
        <span>
          鉴权模式：
          <span class="font-mono font-semibold text-[var(--text-primary)]">{{ authCompat || 'dual' }}</span>
        </span>
        <span class="opacity-40">·</span>
        <span v-if="authCompat === 'strict'">
          strict 下旧版单 token 全部 401，请确保已签发管理员凭证
        </span>
        <span v-else class="text-[var(--text-muted)]">
          建议为每个 Agent 单独签发调用方凭证，避免共享高权限凭证
        </span>
      </div>

      <!-- 无权限态 -->
      <div v-if="!canRead" class="text-center py-14 px-6" data-testid="credentials-forbidden">
        <Icons name="lock" size="30" class="text-[var(--text-muted)]/50 mx-auto mb-2.5" />
        <p class="text-sm font-semibold text-[var(--text-primary)]">当前凭证无权查看凭证清单</p>
        <p class="text-xs text-[var(--text-muted)] mt-1">
          调用方凭证不可读取管理面，请改用管理员或只读凭证登录。
        </p>
      </div>

      <template v-else>
        <div
          v-if="error"
          class="px-6 py-3 bg-[var(--status-danger-bg)] border-b border-[var(--status-danger-border)] text-xs text-[var(--status-danger-fg)]"
          data-testid="credentials-error"
        >
          {{ error }}
        </div>

        <div
          v-if="loading && gatewayKeys.length === 0"
          class="text-center py-14 text-xs text-[var(--text-muted)]"
          data-testid="credentials-loading"
        >
          正在加载凭证…
        </div>

        <div v-else-if="gatewayKeys.length === 0" class="text-center py-14 px-6">
          <Icons name="key" size="28" class="text-[var(--text-muted)]/45 mx-auto mb-2.5" />
          <p class="text-sm font-semibold text-[var(--text-primary)]">暂无分级凭证</p>
          <p class="text-xs text-[var(--text-muted)] mt-1">
            点击右上角「签发凭证」为 Agent 分配调用方凭证，避免共享管理 Token。
          </p>
        </div>

        <div v-else class="overflow-x-auto">
          <table class="w-full text-[13px]" data-testid="credentials-table">
            <thead>
              <tr class="text-left text-[11px] uppercase tracking-wider text-[var(--text-muted)] bg-[var(--surface-table-header)] border-b border-[var(--border-row)]">
                <th class="px-6 py-2.5 font-medium">Key ID</th>
                <th class="px-4 py-2.5 font-medium">作用域</th>
                <th class="px-4 py-2.5 font-medium">前缀 / 尾 4 位</th>
                <th class="px-4 py-2.5 font-medium">状态</th>
                <th class="px-6 py-2.5 font-medium text-right">操作</th>
              </tr>
            </thead>
            <tbody class="divide-y divide-[var(--border-row)]">
              <tr
                v-for="k in gatewayKeys"
                :key="k.id"
                class="hover:bg-[var(--surface-hover)] transition-colors"
                :data-testid="`credentials-row-${k.id}`"
              >
                <td class="px-6 py-3 font-mono font-medium text-[var(--text-primary)]">{{ k.id }}</td>
                <td class="px-4 py-3">
                  <UiBadge :class="scopeBadgeClass[k.scope] || scopeBadgeClass.readonly">
                    {{ scopeName(k.scope) }}
                  </UiBadge>
                </td>
                <td class="px-4 py-3 font-mono text-xs text-[var(--text-muted)]">
                  {{ k.prefix }}…{{ k.last4 }}
                </td>
                <td class="px-4 py-3">
                  <span class="inline-block text-xs font-medium" :class="statusOf(k).cls">
                    <span class="inline-block w-1.5 h-1.5 rounded-full mr-1.5 align-middle" :class="statusOf(k).dot" aria-hidden="true" />
                    {{ statusOf(k).label }}
                  </span>
                </td>
                <td class="px-6 py-3 text-right">
                  <button
                    v-if="canWrite"
                    type="button"
                    class="text-xs font-medium text-[var(--text-muted)] hover:text-[var(--status-danger-fg)] transition-colors cursor-pointer"
                    :data-testid="`credentials-revoke-${k.id}`"
                    @click="revokeTarget = k"
                  >
                    删除
                  </button>
                  <span v-else class="text-[var(--text-muted)]/40 text-xs">—</span>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
      </template>
    </div>

    <!-- 签发弹窗 -->
    <UiModal
      :open="showIssue"
      max-width="md"
      testid="credentials-issue-modal"
      @close="showIssue = false"
    >
      <div class="p-5 space-y-4">
        <h4 class="text-sm font-semibold text-[var(--text-primary)]">签发分级凭证</h4>
        <div class="space-y-3">
          <div>
            <label class="block text-xs font-medium text-[var(--text-secondary)] mb-1">Key ID</label>
            <UiInput
              v-model="form.id"
              type="text"
              mono
              placeholder="例如 agent-ci-1"
              data-testid="credentials-issue-id"
            />
          </div>
          <div>
            <label class="block text-xs font-medium text-[var(--text-secondary)] mb-1">作用域</label>
            <UiSelect
              v-model="form.scope"
              data-testid="credentials-issue-scope"
            >
              <option value="inference">调用方（Agent：推理与额度）</option>
              <option value="readonly">只读（只读运维）</option>
              <option value="admin">管理员（全权）</option>
            </UiSelect>
          </div>
        </div>
        <p v-if="formError" class="text-xs text-[var(--status-danger-fg)]">{{ formError }}</p>
        <div class="flex justify-end gap-2 pt-1">
          <UiButton variant="ghost" size="sm" @click="showIssue = false">取消</UiButton>
          <UiButton variant="default" size="sm" :disabled="submitting" data-testid="credentials-issue-submit" @click="submitIssue">
            {{ submitting ? '签发中…' : '确认签发' }}
          </UiButton>
        </div>
      </div>
    </UiModal>

    <!-- 明文弹窗 -->
    <UiModal
      :open="Boolean(issuedPlaintext)"
      max-width="lg"
      testid="credentials-secret-modal"
      :close-on-backdrop="false"
      @close="closeSecret"
    >
      <div v-if="issuedPlaintext" class="p-5 space-y-4">
        <div class="flex items-center justify-between">
          <h4 class="text-sm font-semibold text-[var(--text-primary)]">凭证明文（仅显示一次）</h4>
          <UiBadge variant="warning" dot>请立即保存</UiBadge>
        </div>
        <p class="text-xs text-[var(--status-warning-fg)] bg-[var(--status-warning-bg)] border border-[var(--status-warning-border)] rounded-xl px-3.5 py-2.5 leading-relaxed">
          关闭本窗口后无法再查看；服务端仅保存哈希值。请立即复制并妥善保存。
        </p>
        <div
          class="font-mono text-xs break-all bg-[var(--surface-inset)] text-[var(--text-primary)] rounded-xl px-3.5 py-3 select-all"
          data-testid="credentials-secret-value"
        >
          {{ issuedPlaintext.api_key }}
        </div>
        <div class="flex justify-end gap-2">
          <UiButton
            variant="outline"
            size="sm"
            class="min-w-[80px]"
            :class="
              copied
                ? 'text-[var(--status-success-fg)]! border-[var(--status-success-border)]! bg-[var(--status-success-bg)]!'
                : ''
            "
            data-testid="credentials-secret-copy"
            @click="copyPlaintext"
          >
            {{ copied ? '已复制' : '复制' }}
          </UiButton>
          <UiButton variant="default" size="sm" data-testid="credentials-secret-close" @click="closeSecret">
            我已保存，关闭
          </UiButton>
        </div>
      </div>
    </UiModal>

    <!-- 删除确认弹窗 -->
    <UiModal
      :open="Boolean(revokeTarget)"
      max-width="md"
      testid="credentials-revoke-modal"
      @close="revokeTarget = null"
    >
      <div v-if="revokeTarget" class="p-5 space-y-4">
        <h4 class="text-sm font-semibold text-[var(--text-primary)]">确认删除</h4>
        <p class="text-xs text-[var(--text-secondary)] leading-relaxed">
          凭证 <span class="font-mono font-semibold text-[var(--text-primary)]">{{ revokeTarget.id }}</span>
          （{{ scopeName(revokeTarget.scope) }}）将被彻底删除且不留记录，使用它的客户端会立即收到 401。此操作不可撤销。
        </p>
        <div class="flex justify-end gap-2">
          <UiButton variant="ghost" size="sm" @click="revokeTarget = null">取消</UiButton>
          <UiButton variant="destructive" size="sm" :disabled="revoking" data-testid="credentials-revoke-confirm" @click="confirmRevoke">
            {{ revoking ? '删除中…' : '确认删除' }}
          </UiButton>
        </div>
      </div>
    </UiModal>

    <!-- 412 冲突弹窗 -->
    <UiModal
      :open="conflictDetected"
      max-width="md"
      testid="credentials-conflict-modal"
      @close="clearConflict"
    >
      <div class="p-5 space-y-4">
        <h4 class="text-sm font-semibold text-[var(--text-primary)]">配置版本冲突</h4>
        <p class="text-xs text-[var(--text-secondary)] leading-relaxed">
          配置已被其他操作修改（412）。请刷新后重试。
        </p>
        <div class="flex justify-end gap-2">
          <UiButton variant="ghost" size="sm" @click="clearConflict">关闭</UiButton>
          <UiButton variant="default" size="sm" @click="clearConflict(); fetchAll()">刷新</UiButton>
        </div>
      </div>
    </UiModal>
  </section>
</template>
