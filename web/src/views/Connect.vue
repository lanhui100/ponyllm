<template>
  <div class="connect-page relative min-h-screen flex items-center justify-center px-4 sm:px-6 lg:px-8 py-10 select-none overflow-hidden">
    <!-- 顶部右侧浮动主题切换 -->
    <div class="fixed top-5 right-5 z-30">
      <button
        type="button"
        class="glass-nav h-10 w-10 rounded-full flex items-center justify-center text-[var(--text-secondary)] hover:text-[var(--text-primary)] transition-colors cursor-pointer"
        :aria-label="theme === 'dark' ? '切换浅色模式' : '切换深色模式'"
        data-testid="theme-toggle-btn"
        @click="toggleTheme"
      >
        <Icons :name="theme === 'dark' ? 'sun' : 'moon'" size="16" />
      </button>
    </div>

    <!-- 5+7 非对称 Apple Liquid Glass Bento 登录容器 -->
    <div class="relative z-10 w-full max-w-[920px] grid grid-cols-1 lg:grid-cols-12 gap-5 items-stretch">
      <!-- 左侧 5 列：单一暖赤陶橙焦点品牌面板 -->
      <section class="lg:col-span-5 orange-focal-card p-7 sm:p-8 flex flex-col justify-between gap-8">
        <div>
          <div class="flex items-center gap-3">
            <div class="rounded-2xl bg-white/14 p-1 ring-1 ring-white/25 backdrop-blur-sm">
              <BrandLogo :size="44" />
            </div>
            <div>
              <div class="text-lg font-bold tracking-[-0.02em] text-white leading-tight">
                PonyLLM
              </div>
              <div class="text-[12px] text-white/78 mt-0.5">
                AI Gateway Console
              </div>
            </div>
          </div>

          <h1 class="mt-7 text-[26px] sm:text-[28px] font-bold tracking-[-0.03em] leading-[1.2] text-white">
            统一大模型路由与遥测控制台
          </h1>
          <p class="mt-3 text-[13.5px] leading-relaxed text-white/82">
            集中管理多服务商模型节点、密钥池健康状态与实时调用链路，让团队接入更稳定、更透明。
          </p>
        </div>

        <ul class="space-y-2.5 text-[13px] text-white/90">
          <li class="flex items-center gap-2.5 px-3.5 py-2.5 rounded-2xl bg-white/10 ring-1 ring-white/15 backdrop-blur-xs">
            <Icons name="globe" size="15" class="text-white/90 shrink-0" />
            <span>多协议统一路由与智能容灾</span>
          </li>
          <li class="flex items-center gap-2.5 px-3.5 py-2.5 rounded-2xl bg-white/10 ring-1 ring-white/15 backdrop-blur-xs">
            <Icons name="activity" size="15" class="text-white/90 shrink-0" />
            <span>实时遥测、耗时分析与调用轨迹</span>
          </li>
          <li class="flex items-center gap-2.5 px-3.5 py-2.5 rounded-2xl bg-white/10 ring-1 ring-white/15 backdrop-blur-xs">
            <Icons name="layers" size="15" class="text-white/90 shrink-0" />
            <span>密钥池治理与团队配额管理</span>
          </li>
        </ul>
      </section>

      <!-- 右侧 7 列：液态玻璃登录面板 -->
      <section class="lg:col-span-7 glass-panel p-7 sm:p-9 flex flex-col justify-between">
        <div>
          <div class="flex items-center justify-between gap-3">
            <div>
              <h2 class="text-[22px] font-bold tracking-[-0.025em] text-[var(--text-primary)]">
                连接网关
              </h2>
              <p class="mt-1 text-[13px] text-[var(--text-secondary)]">
                使用控制台账号登录以管理模型、密钥与调用观测
              </p>
            </div>
            <span
              class="inline-flex items-center gap-1.5 px-2.5 py-1 rounded-full text-[11.5px] font-medium bg-[var(--status-success-bg)] text-[var(--status-success-fg)] border border-[var(--status-success-border)] shrink-0"
            >
              <span class="w-1.5 h-1.5 rounded-full bg-[var(--status-success-dot)]" />
              网关就绪
            </span>
          </div>

          <div v-if="openMode" class="mt-8 text-center py-6 space-y-4">
            <div
              class="w-12 h-12 rounded-2xl bg-[var(--status-success-bg)] text-[var(--status-success-fg)] border border-[var(--status-success-border)] flex items-center justify-center mx-auto"
            >
              <Icons name="check" size="22" />
            </div>
            <div>
              <h3 class="text-[15px] font-semibold text-[var(--text-primary)]">网关已开放访问</h3>
              <p class="mt-1 text-[13px] text-[var(--text-secondary)]">
                当前网关无需账号验证，可直接进入控制台查看与管理。
              </p>
            </div>
            <UiButton
              variant="default"
              size="lg"
              class="w-full min-h-11 mt-2"
              @click="enterDashboard"
            >
              进入控制台
            </UiButton>
          </div>

          <form v-else class="mt-7 space-y-4.5" @submit.prevent="submit">
            <div>
              <label for="username-input" class="block text-[12.5px] font-medium text-[var(--text-secondary)] mb-1.5">
                用户名
              </label>
              <UiInput
                id="username-input"
                v-model="usernameInput"
                type="text"
                size="lg"
                autocomplete="username"
                autocapitalize="none"
                autocorrect="off"
                spellcheck="false"
                placeholder="请输入用户名"
                class="tracking-wide"
                :disabled="loading"
              />
            </div>

            <div>
              <label for="password-input" class="block text-[12.5px] font-medium text-[var(--text-secondary)] mb-1.5">
                密码
              </label>
              <UiInput
                id="password-input"
                v-model="passwordInput"
                type="password"
                size="lg"
                autocomplete="current-password"
                autocapitalize="none"
                autocorrect="off"
                spellcheck="false"
                placeholder="请输入密码"
                class="tracking-wide"
                :disabled="loading"
              />
            </div>

            <div
              v-if="upgradedNotice"
              class="p-3 rounded-xl bg-[var(--status-warning-bg)] border border-[var(--status-warning-border)] text-xs text-[var(--status-warning-fg)] flex items-start gap-2"
            >
              <Icons name="info" size="14" class="mt-0.5 shrink-0" />
              <span class="leading-relaxed">网关版本已更新，请重新登录以继续使用。</span>
            </div>

            <div
              v-if="error"
              class="p-3 rounded-xl bg-[var(--status-danger-bg)] border border-[var(--status-danger-border)] text-xs text-[var(--status-danger-fg)] flex items-start gap-2"
            >
              <Icons name="info" size="14" class="mt-0.5 shrink-0" />
              <span class="error leading-relaxed">{{ error }}</span>
            </div>

            <UiButton
              type="submit"
              variant="default"
              size="lg"
              class="w-full min-h-11 text-sm font-semibold gap-2 mt-1"
              :disabled="loading"
            >
              <Icons v-if="loading" name="refresh" size="15" class="animate-spin" />
              <Icons v-else name="lock" size="15" />
              <span>{{ loading ? '登录中...' : '登录控制台' }}</span>
            </UiButton>
          </form>
        </div>

        <div class="mt-8 pt-5 border-t border-[var(--border-subtle)] flex items-center justify-between text-[12px] text-[var(--text-muted)]">
          <span>PonyLLM Gateway</span>
          <span>本地控制台</span>
        </div>
      </section>
    </div>
  </div>
</template>

<script setup lang="ts">
import { ref, onMounted } from 'vue';
import { useRoute, useRouter } from 'vue-router';
import { useSessionStore } from '../stores/session';
import { useTheme } from '../composables/useTheme';
import { probeOpenMode } from '../router';
import UiInput from '../components/ui/UiInput.vue';
import UiButton from '../components/ui/UiButton.vue';
import Icons from '../components/ui/Icons.vue';
import BrandLogo from '../components/ui/BrandLogo.vue';

const usernameInput = ref('');
const passwordInput = ref('');
const error = ref('');
const loading = ref(false);
const openMode = ref(false);
const upgradedNotice = ref(false);
const route = useRoute();
const router = useRouter();
const session = useSessionStore();
const { theme, toggleTheme } = useTheme();

onMounted(async () => {
  // P2 发版强制 logout: /health 免鉴权，取服务端版本比对；版本变更则清会话。
  try {
    const health = await fetch('/health');
    const body = (await health.json().catch(() => null)) as { version?: unknown } | null;
    const ver = typeof body?.version === 'string' ? body.version : '';
    if (ver !== '' && session.logoutIfGatewayUpgraded(ver)) {
      upgradedNotice.value = true;
    }
  } catch {
    // 网关不可达时不强制 logout，探针/表单提交会给出 DOWN/不可达态。
  }
  // If navigating to /connect explicitly, clear any stale session
  session.logout();
  openMode.value = await probeOpenMode().catch(() => false);
});

function sanitizeRedirect(target: unknown): string {
  if (typeof target !== 'string') {
    return '/dashboard';
  }
  const trimmed = target.trim();
  // Must be an internal path starting with a single slash; strictly disallow protocol-relative,
  // backslash or URI scheme traversal (e.g. "//evil.com", "/\\evil.com", "javascript:", "https:")
  if (!trimmed.startsWith('/') || trimmed.startsWith('//') || trimmed.startsWith('/\\') || trimmed.includes('://')) {
    return '/dashboard';
  }
  return trimmed;
}

async function enterDashboard(): Promise<void> {
  const safeTarget = sanitizeRedirect(route.query.redirect);
  await router.push(safeTarget);
}

/// Web 登录成功后的落点：默认落 /dashboard。
/// 若 URL 携带了合法重定向目标，优先前往重定向页面（如 /dashboard）。
async function enterUserHome(): Promise<void> {
  const target = route.query.redirect ? sanitizeRedirect(route.query.redirect) : '/dashboard';
  await router.push(target);
}

async function submit(): Promise<void> {
  if (loading.value) return;
  error.value = '';
  const username = usernameInput.value.trim();
  const password = passwordInput.value;

  if (username === '' || password === '') {
    error.value = '请输入用户名与密码';
    return;
  }

  loading.value = true;
  try {
    const { loginWithPassword } = await import('../lib/userApi');
    const resp = await loginWithPassword(username, password);
    session.loginWithJwt(resp.access_token, resp.user.role, resp.user.must_change_password, resp.user.permissions);
    await enterUserHome();
  } catch (loginErr) {
    const code = (loginErr as Error & { code?: unknown }).code;
    if (code === 'invalid_credentials') {
      error.value = '用户名或密码错误（401）。';
      return;
    }
    if (code === 'rate_limit_exceeded') {
      error.value = '登录尝试过于频繁，请稍后重试。';
      return;
    }
    error.value = `登录失败：${(loginErr as Error).message ?? '未知错误'}`;
  } finally {
    loading.value = false;
  }
}
</script>

<style scoped>
.connect-page {
  /* Inherit global Apple Liquid Glass typography */
}
</style>
