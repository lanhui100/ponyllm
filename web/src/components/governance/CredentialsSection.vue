<script setup lang="ts">
/**
 * Gateway credential management section (task-28).
 *
 * Design `.agents/notes/web-users-design.md` F1–F7. Every write is server-side
 * guarded (403 for non-admin scopes); UI hiding is convenience only. The
 * one-time plaintext is shown in a dedicated modal and cleared on close — it is
 * never written to storage.
 */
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
  /** Whether the admin write channel is open (server-side gate echo). */
  adminWriteEnabled: boolean;
  /** Current auth compatibility mode (`legacy-only` | `dual` | `strict` | ''). */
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

/** 403 (inference login) means "valid credential, no admin-read": show a hint. */
const canRead = computed(() => !forbidden.value);
const canWrite = computed(() => props.adminWriteEnabled && canRead.value);

const scopeBadgeClass: Record<string, string> = {
  admin: 'bg-rose-100 text-rose-700 border-rose-200',
  inference: 'bg-sky-100 text-sky-700 border-sky-200',
  readonly: 'bg-slate-100 text-slate-600 border-slate-200',
};

/**
 * Display-layer scope labels (2026-09-21): backend scope names
 * (`admin|inference|readonly`) are a frozen API contract and must keep flowing
 * verbatim in requests, ids and testids — but users see these friendly names.
 */
const scopeLabel: Record<string, string> = {
  admin: '管理员',
  inference: '调用方',
  readonly: '只读',
};

function scopeName(scope: string): string {
  return scopeLabel[scope] ?? scope;
}

function statusOf(k: GatewayKeyView): { label: string; cls: string } {
  // Hard-delete semantic: deleted rows never render, so there is no '已吊销' state.
  if (k.expires_at && k.expires_at * 1000 < Date.now()) {
    return { label: '已过期', cls: 'text-amber-600' };
  }
  return { label: '生效中', cls: 'text-emerald-600' };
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
    // Hard delete: the row is gone for good — drop it from local memory too.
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
  <section class="space-y-4">
    <!-- auth mode / legacy banner (F4) -->
    <div
      class="swiss-card flex flex-wrap items-center gap-2 px-4 py-3 text-[13px]"
      :class="authCompat === 'strict' ? 'border-amber-200 bg-amber-50/60' : ''"
      data-testid="credentials-auth-banner"
    >
      <Icons name="lock" size="16" class="text-slate-400" />
      <span class="text-slate-600">
        鉴权兼容模式：<span class="font-mono font-semibold text-slate-900">{{ authCompat || 'dual' }}</span>
      </span>
      <span v-if="authCompat === 'strict'" class="text-amber-700">
        strict 下旧版单 token 全部 401，请确保已签发管理员级凭证再用
      </span>
      <span v-else class="text-slate-500">
        旧版单 token（legacy）仍可用；建议为 agent 单独签发调用方凭证
      </span>
    </div>

    <div class="flex items-center justify-between">
      <div>
        <h3 class="text-base font-semibold text-slate-900">网关访问凭证</h3>
        <p class="text-[13px] text-slate-500 mt-0.5">
          分级凭证：管理员（全权）/ 调用方（仅推理 + 额度）/ 只读（仅查看）。明文只在签发时显示一次。
        </p>
      </div>
      <div class="flex items-center gap-2">
        <UiButton
          v-if="canWrite"
          variant="secondary"
          data-testid="credentials-refresh"
          @click="fetchAll()"
        >
          刷新
        </UiButton>
        <UiButton
          v-if="canWrite"
          variant="default"
          data-testid="credentials-issue"
          @click="openIssue"
        >
          + 签发凭证
        </UiButton>
      </div>
    </div>

    <!-- inference login: no admin-read at all (F5) -->
    <div v-if="!canRead" class="text-center py-16 swiss-card" data-testid="credentials-forbidden">
      <Icons name="lock" size="36" class="text-slate-300 mx-auto mb-2.5" />
      <p class="text-base font-semibold text-slate-800">当前凭证无权查看凭证清单</p>
      <p class="text-sm text-slate-500 mt-1">
        调用方凭证不可读取管理面（防 agent 窥视凭证）。请改用管理员或只读凭证登录。
      </p>
    </div>

    <template v-else>
      <div v-if="error" class="swiss-card px-4 py-3 text-[13px] text-rose-600" data-testid="credentials-error">
        {{ error }}
      </div>

      <div
        v-if="loading && gatewayKeys.length === 0"
        class="text-center py-16 swiss-card text-sm text-slate-500"
        data-testid="credentials-loading"
      >
        正在加载凭证…
      </div>

      <div v-else-if="gatewayKeys.length === 0" class="text-center py-16 swiss-card">
        <Icons name="key" size="36" class="text-slate-300 mx-auto mb-2.5" />
        <p class="text-base font-semibold text-slate-800">暂无分级凭证</p>
        <p class="text-sm text-slate-500 mt-1">
          点击「+ 签发凭证」为 agent 分配调用方凭证，避免共享管理 token
        </p>
      </div>

      <div v-else class="swiss-card overflow-hidden">
        <table class="w-full text-[13px]" data-testid="credentials-table">
          <thead>
            <tr class="text-left text-slate-500 border-b border-slate-100">
              <th class="px-4 py-2.5 font-medium">Key ID</th>
              <th class="px-4 py-2.5 font-medium">作用域</th>
              <th class="px-4 py-2.5 font-medium">前缀 / 尾 4 位</th>
              <th class="px-4 py-2.5 font-medium">状态</th>
              <th class="px-4 py-2.5 font-medium text-right">操作</th>
            </tr>
          </thead>
          <tbody>
            <tr
              v-for="k in gatewayKeys"
              :key="k.id"
              class="border-b border-slate-50 last:border-0"
              :data-testid="`credentials-row-${k.id}`"
            >
              <td class="px-4 py-2.5 font-mono text-slate-900">{{ k.id }}</td>
              <td class="px-4 py-2.5">
                <UiBadge :class="scopeBadgeClass[k.scope] || scopeBadgeClass.readonly">
                  {{ scopeName(k.scope) }}
                </UiBadge>
              </td>
              <td class="px-4 py-2.5 font-mono text-slate-500">
                {{ k.prefix }}…{{ k.last4 }}
              </td>
              <td class="px-4 py-2.5">
                <span :class="statusOf(k).cls">{{ statusOf(k).label }}</span>
              </td>
              <td class="px-4 py-2.5 text-right">
                <button
                  v-if="canWrite"
                  type="button"
                  class="text-rose-600 hover:text-rose-700 text-[13px] cursor-pointer"
                  :data-testid="`credentials-revoke-${k.id}`"
                  @click="revokeTarget = k"
                >
                  删除
                </button>
                <span v-else class="text-slate-300 text-[13px]">—</span>
                <span v-else class="text-slate-300 text-[13px]">—</span>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </template>

    <!-- issue modal -->
    <UiModal
      :open="showIssue"
      max-width="md"
      testid="credentials-issue-modal"
      @close="showIssue = false"
    >
      <div class="p-5">
        <h4 class="text-base font-semibold text-slate-900 mb-3">签发分级凭证</h4>
        <label class="block text-[13px] text-slate-600 mb-1">Key ID</label>
        <UiInput
          v-model="form.id"
          type="text"
          mono
          placeholder="e.g. agent-ci-1"
          class="mb-3"
          data-testid="credentials-issue-id"
        />
        <label class="block text-[13px] text-slate-600 mb-1">作用域</label>
        <UiSelect
          v-model="form.scope"
          class="mb-3"
          data-testid="credentials-issue-scope"
        >
          <option value="inference">调用方（agent：推理 + 额度）</option>
          <option value="readonly">只读（只读运维）</option>
          <option value="admin">管理员（全权）</option>
        </UiSelect>
        <p v-if="formError" class="text-[13px] text-rose-600 mb-2">{{ formError }}</p>
        <div class="flex justify-end gap-2 mt-2">
          <UiButton variant="secondary" @click="showIssue = false">取消</UiButton>
          <UiButton variant="default" :disabled="submitting" data-testid="credentials-issue-submit" @click="submitIssue">
            {{ submitting ? '签发中…' : '确认签发' }}
          </UiButton>
        </div>
      </div>
    </UiModal>

    <!-- one-time plaintext modal (never persisted; cleared on close) -->
    <UiModal
      :open="Boolean(issuedPlaintext)"
      max-width="lg"
      testid="credentials-secret-modal"
      :close-on-backdrop="false"
      @close="closeSecret"
    >
      <div v-if="issuedPlaintext" class="p-5">
        <h4 class="text-base font-semibold text-slate-900 mb-2">凭证明文（仅显示一次）</h4>
        <p class="text-[13px] text-amber-700 mb-3">
          关闭本窗口后无法再查看；服务端只保存哈希。请立即复制并妥善保存。
        </p>
        <div class="font-mono text-[13px] break-all bg-slate-50 border border-slate-200 rounded-lg px-3 py-2 mb-3 select-all" data-testid="credentials-secret-value">
          {{ issuedPlaintext.api_key }}
        </div>
        <div class="flex justify-end gap-2">
          <UiButton
            variant="secondary"
            class="min-w-[76px]"
            :class="copied ? 'text-emerald-700! border-emerald-200! bg-emerald-50/80!' : ''"
            data-testid="credentials-secret-copy"
            @click="copyPlaintext"
          >
            {{ copied ? '已复制' : '复制' }}
          </UiButton>
          <UiButton variant="default" data-testid="credentials-secret-close" @click="closeSecret">
            我已保存，关闭
          </UiButton>
        </div>
      </div>
    </UiModal>

    <!-- revoke confirm -->
    <UiModal
      :open="Boolean(revokeTarget)"
      max-width="md"
      testid="credentials-revoke-modal"
      @close="revokeTarget = null"
    >
      <div v-if="revokeTarget" class="p-5">
        <h4 class="text-base font-semibold text-slate-900 mb-2">确认删除</h4>
        <p class="text-[13px] text-slate-600 mb-4">
          凭证 <span class="font-mono font-semibold">{{ revokeTarget.id }}</span>
          （{{ revokeTarget.scope }}）将被彻底删除且不留记录，使用它的客户端会立即收到 401。此操作不可撤销。
        </p>
        <div class="flex justify-end gap-2">
          <UiButton variant="secondary" @click="revokeTarget = null">取消</UiButton>
          <UiButton variant="destructive" :disabled="revoking" data-testid="credentials-revoke-confirm" @click="confirmRevoke">
            {{ revoking ? '删除中…' : '确认删除' }}
          </UiButton>
        </div>
      </div>
    </UiModal>

    <!-- 412 conflict -->
    <UiModal
      :open="conflictDetected"
      max-width="md"
      testid="credentials-conflict-modal"
      @close="clearConflict"
    >
      <div class="p-5">
        <h4 class="text-base font-semibold text-slate-900 mb-2">配置版本冲突</h4>
        <p class="text-[13px] text-slate-600 mb-4">
          配置已被其他操作修改（412）。请刷新后重试。
        </p>
        <div class="flex justify-end gap-2">
          <UiButton variant="secondary" @click="clearConflict">关闭</UiButton>
          <UiButton variant="default" @click="clearConflict(); fetchAll()">刷新</UiButton>
        </div>
      </div>
    </UiModal>
  </section>
</template>
