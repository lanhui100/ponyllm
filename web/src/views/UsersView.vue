<script setup lang="ts">
// B003: admin user governance panel (JWT admin only, /api/user/admin/users).
import { computed, onMounted, ref } from 'vue';
import PageShell from '../components/ui/PageShell.vue';
import UiCard from '../components/ui/UiCard.vue';
import UiEmptyState from '../components/ui/UiEmptyState.vue';
import UiInput from '../components/ui/UiInput.vue';
import UiPageHeader from '../components/ui/UiPageHeader.vue';
import UiSelect from '../components/ui/UiSelect.vue';
import UiSkeleton from '../components/ui/UiSkeleton.vue';
import UiButton from '../components/ui/UiButton.vue';
import UiBadge from '../components/ui/UiBadge.vue';
import Icons from '../components/ui/Icons.vue';
import NavBar from '../components/NavBar.vue';
import {
  listAdminUsers,
  createAdminUser,
  updateAdminUser,
  deleteAdminUser,
  resetAdminUserPassword,
  resetAdminUserUsage,
  type AdminUserView,
} from '../lib/userApi';
import { useToast } from '../composables/useToast';

const rows = ref<AdminUserView[]>([]);
const loading = ref(true);
const error = ref('');
const { toast } = useToast();

// Create form
const username = ref('');
const password = ref('');
const role = ref<'admin' | 'user'>('user');
const displayName = ref('');
const allowedModels = ref('');
const maxTokens = ref<number | null>(null);
const creating = ref(false);

// Reset-password form (inline per row)
const resetPasswordFor = ref<string | null>(null);
const resetPasswordValue = ref('');
const resetPasswordTargetName = computed(() => {
  if (!resetPasswordFor.value) return '';
  const u = rows.value.find((item) => item.id === resetPasswordFor.value);
  return u?.username ?? u?.id ?? resetPasswordFor.value;
});

async function refresh(): Promise<void> {
  loading.value = true;
  error.value = '';
  try {
    rows.value = await listAdminUsers();
  } catch (e) {
    error.value = (e as Error).message ?? '加载用户列表失败';
  } finally {
    loading.value = false;
  }
}

onMounted(() => {
  void refresh();
});

async function handleCreate(): Promise<void> {
  if (creating.value) return;
  const uname = username.value.trim();
  if (uname === '' || password.value === '') {
    error.value = '用户名与密码不能为空';
    return;
  }
  creating.value = true;
  error.value = '';
  try {
    const models = allowedModels.value
      .split(',')
      .map((s) => s.trim())
      .filter((s) => s !== '');
    await createAdminUser({
      username: uname,
      password: password.value,
      role: role.value,
      name: displayName.value.trim() || undefined,
      allowed_models: models.length > 0 ? models : undefined,
      max_tokens: maxTokens.value ?? undefined,
    });
    username.value = '';
    password.value = '';
    role.value = 'user';
    displayName.value = '';
    allowedModels.value = '';
    maxTokens.value = null;
    toast.success('用户已创建');
    await refresh();
  } catch (e) {
    error.value = (e as Error).message ?? '创建失败';
  } finally {
    creating.value = false;
  }
}

async function handleToggle(user: AdminUserView): Promise<void> {
  try {
    await updateAdminUser(user.id, { enabled: !user.enabled });
    toast.success(user.enabled ? '用户已停用' : '用户已启用');
    await refresh();
  } catch (e) {
    error.value = (e as Error).message ?? '操作失败';
  }
}

async function handleRoleToggle(user: AdminUserView): Promise<void> {
  try {
    await updateAdminUser(user.id, { role: user.role === 'admin' ? 'user' : 'admin' });
    toast.success('角色已更新');
    await refresh();
  } catch (e) {
    error.value = (e as Error).message ?? '角色更新失败';
  }
}

async function handleResetUsage(user: AdminUserView): Promise<void> {
  try {
    await resetAdminUserUsage(user.id);
    toast.success('用量已重置');
    await refresh();
  } catch (e) {
    error.value = (e as Error).message ?? '用量重置失败';
  }
}

async function handleDelete(user: AdminUserView): Promise<void> {
  try {
    await deleteAdminUser(user.id);
    toast.success('用户已删除');
    await refresh();
  } catch (e) {
    error.value = (e as Error).message ?? '删除失败';
  }
}

function beginResetPassword(user: AdminUserView): void {
  resetPasswordFor.value = user.id;
  resetPasswordValue.value = '';
}

async function confirmResetPassword(): Promise<void> {
  const uid = resetPasswordFor.value;
  if (!uid) return;
  if (resetPasswordValue.value === '') {
    error.value = '新密码不能为空';
    return;
  }
  try {
    await resetAdminUserPassword(uid, resetPasswordValue.value);
    toast.success('密码已重置（旧 JWT 全部失效）');
    resetPasswordFor.value = null;
    resetPasswordValue.value = '';
  } catch (e) {
    error.value = (e as Error).message ?? '密码重置失败';
  }
}

function fmtTokens(n: number | null): string {
  return n === null ? '∞' : String(n);
}

function fmtModels(list: string[] | null): string {
  return list && list.length > 0 ? list.join(', ') : '全部模型';
}
</script>

<template>
  <div class="min-h-screen text-[var(--text-primary)]">
    <NavBar />
    <PageShell class="space-y-6">
      <UiPageHeader
        title="用户管理"
        description="管理员专用：创建/停用/删除用户、设置角色、重置密码与用量。"
        class="mb-0!"
      />

      <div v-if="error" role="alert" class="p-2.5 rounded-lg bg-[var(--status-danger-bg)] border border-[var(--status-danger-border)] text-xs text-[var(--status-danger-fg)]">
        <span class="error">{{ error }}</span>
      </div>

      <!-- Create form -->
      <UiCard class="p-5">
        <h2 class="text-sm font-semibold text-[var(--text-primary)] mb-3">创建用户</h2>
        <form @submit.prevent="handleCreate">
        <div class="grid grid-cols-1 sm:grid-cols-2 gap-3">
          <div>
            <label for="user-username" class="block text-xs font-medium text-[var(--text-secondary)] mb-1.5">用户名（唯一） <span class="text-[var(--status-danger-fg)]">*</span></label>
            <UiInput id="user-username" v-model="username" type="text" size="lg" placeholder="例如 alice" />
          </div>
          <div>
            <label for="user-password" class="block text-xs font-medium text-[var(--text-secondary)] mb-1.5">初始密码 <span class="text-[var(--status-danger-fg)]">*</span></label>
            <UiInput id="user-password" v-model="password" type="password" size="lg" autocomplete="new-password" placeholder="至少 1 字符" />
          </div>
          <div>
            <label for="user-display-name" class="block text-xs font-medium text-[var(--text-secondary)] mb-1.5">显示名（可选）</label>
            <UiInput id="user-display-name" v-model="displayName" type="text" size="lg" placeholder="Alice" />
          </div>
          <div>
            <label for="user-role" class="block text-xs font-medium text-[var(--text-secondary)] mb-1.5">角色</label>
            <UiSelect id="user-role" v-model="role" size="lg">
              <option value="user">user（普通用户）</option>
              <option value="admin">admin（管理员）</option>
            </UiSelect>
          </div>
          <div>
            <label for="user-models" class="block text-xs font-medium text-[var(--text-secondary)] mb-1.5">
              模型白名单（逗号分隔，留空=全部）
            </label>
            <UiInput id="user-models" v-model="allowedModels" type="text" size="lg" mono placeholder="gpt-4o-mini, deepseek/*" class="tracking-wide" />
          </div>
          <div>
            <label for="user-max-tokens" class="block text-xs font-medium text-[var(--text-secondary)] mb-1.5">用户级用量上限（留空=不限）</label>
            <UiInput id="user-max-tokens" v-model="maxTokens" type="number" size="lg" min="0" placeholder="1000000" />
          </div>
        </div>
        <div class="mt-4 flex justify-end">
          <UiButton type="submit" :disabled="creating">
            <Icons v-if="creating" name="refresh" size="14" class="animate-spin" />
            <Icons v-else name="plus" size="14" />
            <span>{{ creating ? '创建中...' : '创建用户' }}</span>
          </UiButton>
        </div>
        </form>
      </UiCard>

      <!-- Reset password inline -->
      <Transition name="pony-expand" mode="out-in">
        <div
          v-if="resetPasswordFor"
          :key="resetPasswordFor"
          class="rounded-2xl border border-[var(--status-warning-border)] bg-[var(--status-warning-bg)] p-4 space-y-2.5"
        >
          <label for="reset-user-password" class="block text-xs font-medium text-[var(--status-warning-fg)]">
            正在重置用户 <span class="font-mono font-semibold">{{ resetPasswordTargetName }}</span> 的密码（旧 JWT 将立即失效）
          </label>
          <div class="flex flex-col sm:flex-row items-stretch sm:items-center gap-2.5">
            <UiInput
              id="reset-user-password"
              v-model="resetPasswordValue"
              type="password"
              autocomplete="new-password"
              size="lg"
              placeholder="输入新密码"
              class="flex-1"
            />
            <div class="flex items-center gap-2 shrink-0">
              <UiButton variant="default" @click="confirmResetPassword">
                <span>确认重置</span>
              </UiButton>
              <UiButton variant="ghost" @click="resetPasswordFor = null">
                <span>取消</span>
              </UiButton>
            </div>
          </div>
        </div>
      </Transition>

      <!-- User list -->
      <UiCard class="p-5">
        <h2 class="text-sm font-semibold text-[var(--text-primary)] mb-3">用户列表</h2>
        <div v-if="loading" class="space-y-2.5 py-2" role="status" aria-busy="true" aria-label="正在加载用户列表" data-testid="users-skeleton">
          <div v-for="i in 3" :key="i" class="flex items-center justify-between gap-3 p-3 rounded-lg border border-[var(--border-row)] bg-[var(--surface-inset)]">
            <div class="space-y-2 flex-1">
              <UiSkeleton width="120px" height="16px" />
              <UiSkeleton width="200px" height="12px" />
            </div>
            <div class="flex gap-2">
              <UiSkeleton variant="rect" width="60px" height="32px" />
              <UiSkeleton variant="rect" width="60px" height="32px" />
            </div>
          </div>
        </div>
        <UiEmptyState
          v-else-if="rows.length === 0"
          icon="info"
          title="还没有用户。"
          compact
        />
        <div v-else class="space-y-2.5">
          <div
            v-for="user in rows"
            :key="user.id"
            class="flex flex-col sm:flex-row sm:items-center justify-between gap-3 p-3 rounded-lg border border-[var(--border-subtle)] bg-[var(--surface-inset)]"
          >
            <div class="min-w-0 space-y-1">
              <div class="flex items-center gap-2">
                <span class="text-sm font-medium text-[var(--text-primary)] truncate">{{ user.username ?? user.id }}</span>
                <UiBadge :variant="user.enabled ? 'success' : 'secondary'">
                  {{ user.enabled ? '启用' : '停用' }}
                </UiBadge>
                <UiBadge :variant="user.role === 'admin' ? 'warning' : 'default'">
                  {{ user.role }}
                </UiBadge>
              </div>
              <div class="text-[11px] text-[var(--text-muted)] font-mono truncate">{{ user.id }}</div>
              <div class="text-[11px] text-[var(--text-muted)] tabular-nums">
                模型：{{ fmtModels(user.allowed_models) }} · 用量 {{ user.used_tokens }} / {{ fmtTokens(user.max_tokens) }}
              </div>
            </div>
            <div class="flex items-center gap-2 shrink-0 flex-wrap">
              <UiButton variant="secondary" size="sm" @click="handleToggle(user)">
                {{ user.enabled ? '停用' : '启用' }}
              </UiButton>
              <UiButton variant="outline" size="sm" @click="handleRoleToggle(user)">
                <span>改角色</span>
              </UiButton>
              <UiButton variant="outline" size="sm" @click="beginResetPassword(user)">
                <span>重置密码</span>
              </UiButton>
              <UiButton variant="outline" size="sm" @click="handleResetUsage(user)">
                <span>重置用量</span>
              </UiButton>
              <UiButton variant="destructive" size="sm" @click="handleDelete(user)">
                <span>删除</span>
              </UiButton>
            </div>
          </div>
        </div>
      </UiCard>
    </PageShell>
  </div>
</template>

<style scoped>
.pony-expand-enter-active {
  transition: opacity var(--dur-smooth, 220ms) var(--ease-out-expo, cubic-bezier(0.16, 1, 0.3, 1)),
    transform var(--dur-smooth, 220ms) var(--ease-out-expo, cubic-bezier(0.16, 1, 0.3, 1));
}
.pony-expand-leave-active {
  transition: opacity var(--dur-instant, 120ms) ease-out;
}
.pony-expand-enter-from {
  opacity: 0;
  transform: translateY(-4px);
}
.pony-expand-leave-to {
  opacity: 0;
}
@media (prefers-reduced-motion: reduce) {
  .pony-expand-enter-active,
  .pony-expand-leave-active {
    transition-duration: 1ms !important;
  }
  .pony-expand-enter-from {
    transform: none;
  }
}
</style>
