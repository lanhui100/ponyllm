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

function isActive(path: string): boolean {
  return route.path === path;
}

function handleLogout() {
  session.logout();
  void router.push('/connect');
}
</script>

<template>
  <div class="sticky top-0 z-40 px-4 sm:px-6 lg:px-8 pt-3 pb-2 pointer-events-none">
    <header
      class="glass-nav pointer-events-auto max-w-[1440px] mx-auto h-14 px-3.5 sm:px-4 rounded-2xl flex items-center justify-between gap-4 transition-[background-color,border-color,box-shadow] duration-200"
    >
      <div class="flex items-center gap-4 sm:gap-5 min-w-0">
        <router-link to="/dashboard" class="flex items-center gap-2.5 shrink-0 group">
          <BrandLogo :size="28" />
          <span class="font-semibold text-[15px] tracking-[-0.02em] text-[var(--text-primary)]">
            PonyLLM
          </span>
        </router-link>

        <!-- Frosted recessed Tab rail with unmistakable active pill + terracotta indicator -->
        <nav
          aria-label="主导航"
          class="flex items-center gap-0.5 p-1 rounded-xl bg-[var(--surface-segment-track)] border border-[var(--surface-inset-border)] text-[13px] font-medium overflow-x-auto no-scrollbar"
        >
          <router-link
            to="/dashboard"
            :aria-current="isActive('/dashboard') ? 'page' : undefined"
            class="relative px-3.5 py-1.5 rounded-[9px] whitespace-nowrap transition-[color,background-color,box-shadow] duration-150"
            :class="
              isActive('/dashboard')
                ? 'bg-[var(--surface-elevated)] text-[var(--text-primary)] font-semibold shadow-[0_1px_3px_rgba(22,21,20,0.10),0_1px_1px_rgba(22,21,20,0.05)] ring-1 ring-[var(--border-subtle)] after:content-[\'\'] after:absolute after:left-3.5 after:right-3.5 after:bottom-[2px] after:h-[2px] after:rounded-full after:bg-[var(--accent-primary)]'
                : 'text-[var(--text-secondary)] hover:text-[var(--text-primary)] hover:bg-[var(--surface-hover)]'
            "
          >
            Dashboard
          </router-link>
          <router-link
            to="/governance"
            :aria-current="isActive('/governance') ? 'page' : undefined"
            class="relative px-3.5 py-1.5 rounded-[9px] whitespace-nowrap transition-[color,background-color,box-shadow] duration-150"
            :class="
              isActive('/governance')
                ? 'bg-[var(--surface-elevated)] text-[var(--text-primary)] font-semibold shadow-[0_1px_3px_rgba(22,21,20,0.10),0_1px_1px_rgba(22,21,20,0.05)] ring-1 ring-[var(--border-subtle)] after:content-[\'\'] after:absolute after:left-3.5 after:right-3.5 after:bottom-[2px] after:h-[2px] after:rounded-full after:bg-[var(--accent-primary)]'
                : 'text-[var(--text-secondary)] hover:text-[var(--text-primary)] hover:bg-[var(--surface-hover)]'
            "
          >
            模型管理
          </router-link>
          <router-link
            to="/recorder"
            :aria-current="isActive('/recorder') ? 'page' : undefined"
            class="relative px-3.5 py-1.5 rounded-[9px] whitespace-nowrap transition-[color,background-color,box-shadow] duration-150"
            :class="
              isActive('/recorder')
                ? 'bg-[var(--surface-elevated)] text-[var(--text-primary)] font-semibold shadow-[0_1px_3px_rgba(22,21,20,0.10),0_1px_1px_rgba(22,21,20,0.05)] ring-1 ring-[var(--border-subtle)] after:content-[\'\'] after:absolute after:left-3.5 after:right-3.5 after:bottom-[2px] after:h-[2px] after:rounded-full after:bg-[var(--accent-primary)]'
                : 'text-[var(--text-secondary)] hover:text-[var(--text-primary)] hover:bg-[var(--surface-hover)]'
            "
          >
            轨迹
          </router-link>
          <!-- B003: user self-service token panel (any authenticated session) -->
          <router-link
            v-if="session.hasSession()"
            to="/tokens"
            :aria-current="isActive('/tokens') ? 'page' : undefined"
            class="relative px-3.5 py-1.5 rounded-[9px] whitespace-nowrap transition-[color,background-color,box-shadow] duration-150"
            :class="
              isActive('/tokens')
                ? 'bg-[var(--surface-elevated)] text-[var(--text-primary)] font-semibold shadow-[0_1px_3px_rgba(22,21,20,0.10),0_1px_1px_rgba(22,21,20,0.05)] ring-1 ring-[var(--border-subtle)] after:content-[\'\'] after:absolute after:left-3.5 after:right-3.5 after:bottom-[2px] after:h-[2px] after:rounded-full after:bg-[var(--accent-primary)]'
                : 'text-[var(--text-secondary)] hover:text-[var(--text-primary)] hover:bg-[var(--surface-hover)]'
            "
          >
            我的 Token
          </router-link>
          <!-- B003: admin user governance (admin role only) -->
          <router-link
            v-if="session.role === 'admin'"
            to="/users"
            :aria-current="isActive('/users') ? 'page' : undefined"
            class="relative px-3.5 py-1.5 rounded-[9px] whitespace-nowrap transition-[color,background-color,box-shadow] duration-150"
            :class="
              isActive('/users')
                ? 'bg-[var(--surface-elevated)] text-[var(--text-primary)] font-semibold shadow-[0_1px_3px_rgba(22,21,20,0.10),0_1px_1px_rgba(22,21,20,0.05)] ring-1 ring-[var(--border-subtle)] after:content-[\'\'] after:absolute after:left-3.5 after:right-3.5 after:bottom-[2px] after:h-[2px] after:rounded-full after:bg-[var(--accent-primary)]'
                : 'text-[var(--text-secondary)] hover:text-[var(--text-primary)] hover:bg-[var(--surface-hover)]'
            "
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
