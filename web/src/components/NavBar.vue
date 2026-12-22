<script setup lang="ts">
import { useRouter, useRoute } from 'vue-router';
import { useSessionStore } from '../stores/session';
import { useTheme } from '../composables/useTheme';
import Icons from './ui/Icons.vue';
import BrandLogo from './ui/BrandLogo.vue';
import UiButton from './ui/UiButton.vue';
import UiTooltip from './ui/UiTooltip.vue';

const router = useRouter();
const route = useRoute();
const session = useSessionStore();
const { theme, toggleTheme } = useTheme();

function handleLogout() {
  session.logout();
  void router.push('/connect');
}
</script>

<template>
  <div class="sticky top-0 z-40 px-4 sm:px-6 lg:px-8 pt-3 pb-2 pointer-events-none">
    <header
      class="glass-nav pointer-events-auto max-w-[1440px] mx-auto h-13 px-3.5 sm:px-4 rounded-2xl flex items-center justify-between gap-4 transition-colors"
    >
      <div class="flex items-center gap-5 min-w-0">
        <router-link to="/dashboard" class="flex items-center gap-2.5 shrink-0 group">
          <BrandLogo :size="28" />
          <span class="font-semibold text-[15px] tracking-[-0.02em] text-[var(--text-primary)]">
            PonyLLM
          </span>
        </router-link>

        <nav class="flex items-center gap-1 text-[13px] font-medium overflow-x-auto no-scrollbar">
          <router-link
            to="/dashboard"
            class="px-3 py-1.5 rounded-xl whitespace-nowrap transition-[color,background-color,box-shadow] duration-150 text-[var(--text-secondary)] hover:text-[var(--text-primary)] hover:bg-[var(--surface-hover)]"
            :class="{
              'text-[var(--text-primary)]! bg-[var(--surface-elevated)]! font-semibold shadow-2xs ring-1 ring-[var(--border-subtle)]':
                route.path === '/dashboard',
            }"
          >
            Dashboard
          </router-link>
          <router-link
            to="/governance"
            class="px-3 py-1.5 rounded-xl whitespace-nowrap transition-[color,background-color,box-shadow] duration-150 text-[var(--text-secondary)] hover:text-[var(--text-primary)] hover:bg-[var(--surface-hover)]"
            :class="{
              'text-[var(--text-primary)]! bg-[var(--surface-elevated)]! font-semibold shadow-2xs ring-1 ring-[var(--border-subtle)]':
                route.path === '/governance',
            }"
          >
            模型管理
          </router-link>
          <router-link
            to="/recorder"
            class="px-3 py-1.5 rounded-xl whitespace-nowrap transition-[color,background-color,box-shadow] duration-150 text-[var(--text-secondary)] hover:text-[var(--text-primary)] hover:bg-[var(--surface-hover)]"
            :class="{
              'text-[var(--text-primary)]! bg-[var(--surface-elevated)]! font-semibold shadow-2xs ring-1 ring-[var(--border-subtle)]':
                route.path === '/recorder',
            }"
          >
            轨迹
          </router-link>
          <!-- B003: user self-service token panel (any authenticated session) -->
          <router-link
            v-if="session.hasSession()"
            to="/tokens"
            class="px-3 py-1.5 rounded-xl whitespace-nowrap transition-[color,background-color,box-shadow] duration-150 text-[var(--text-secondary)] hover:text-[var(--text-primary)] hover:bg-[var(--surface-hover)]"
            :class="{
              'text-[var(--text-primary)]! bg-[var(--surface-elevated)]! font-semibold shadow-2xs ring-1 ring-[var(--border-subtle)]':
                route.path === '/tokens',
            }"
          >
            我的 Token
          </router-link>
          <!-- B003: admin user governance (admin role only) -->
          <router-link
            v-if="session.role === 'admin'"
            to="/users"
            class="px-3 py-1.5 rounded-xl whitespace-nowrap transition-[color,background-color,box-shadow] duration-150 text-[var(--text-secondary)] hover:text-[var(--text-primary)] hover:bg-[var(--surface-hover)]"
            :class="{
              'text-[var(--text-primary)]! bg-[var(--surface-elevated)]! font-semibold shadow-2xs ring-1 ring-[var(--border-subtle)]':
                route.path === '/users',
            }"
          >
            用户管理
          </router-link>
        </nav>
      </div>

      <div class="flex items-center gap-1.5 shrink-0">
        <UiTooltip :content="theme === 'dark' ? '切换浅色模式' : '切换深色模式'">
          <UiButton
            variant="ghost"
            size="icon"
            :aria-label="theme === 'dark' ? '切换浅色模式' : '切换深色模式'"
            data-testid="theme-toggle-btn"
            class="text-[var(--text-secondary)] hover:text-[var(--text-primary)]"
            @click="toggleTheme"
          >
            <Icons :name="theme === 'dark' ? 'sun' : 'moon'" size="15" />
          </UiButton>
        </UiTooltip>

        <UiTooltip content="退出网关连接">
          <UiButton
            variant="ghost"
            size="sm"
            class="text-[var(--text-secondary)] hover:text-[var(--status-danger-fg)] hover:bg-[var(--status-danger-bg)] text-[13px] gap-1.5 font-medium"
            @click="handleLogout"
          >
            <Icons name="lock" size="14" />
            <span>退出</span>
          </UiButton>
        </UiTooltip>
      </div>
    </header>
  </div>
</template>
