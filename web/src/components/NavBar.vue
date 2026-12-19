<script setup lang="ts">
import { useRouter, useRoute } from 'vue-router';
import { useSessionStore } from '../stores/session';
import Icons from './ui/Icons.vue';
import PonyLogo from './ui/PonyLogo.vue';
import UiButton from './ui/UiButton.vue';
import UiTooltip from './ui/UiTooltip.vue';

const router = useRouter();
const route = useRoute();
const session = useSessionStore();

function handleLogout() {
  session.logout();
  void router.push('/connect');
}
</script>

<template>
  <header class="glass-nav h-14 sticky top-0 z-40 px-4 sm:px-6 lg:px-8 flex items-center justify-between transition-colors">
    <div class="flex items-center gap-7">
      <div class="flex items-center gap-2.5">
        <PonyLogo :size="32" />
        <span class="font-bold text-[15px] tracking-tight text-slate-900">PonyLLM</span>
      </div>

      <nav class="flex items-center gap-1.5 text-sm font-medium">
        <router-link
          to="/dashboard"
          class="px-3 py-1.5 rounded-lg transition-[color,background-color,border-color,box-shadow,transform,opacity] duration-150 text-slate-600 hover:text-slate-950 hover:bg-slate-900/[0.04]"
          :class="{ 'text-slate-950! bg-white/95! font-semibold shadow-[0_1px_2px_rgba(15,23,42,0.06)] ring-1 ring-slate-900/[0.06]': route.path === '/dashboard' }"
        >
          Dashboard
        </router-link>
        <router-link
          to="/governance"
          class="px-3 py-1.5 rounded-lg transition-[color,background-color,border-color,box-shadow,transform,opacity] duration-150 text-slate-600 hover:text-slate-950 hover:bg-slate-900/[0.04]"
          :class="{ 'text-slate-950! bg-white/95! font-semibold shadow-[0_1px_2px_rgba(15,23,42,0.06)] ring-1 ring-slate-900/[0.06]': route.path === '/governance' }"
        >
          模型管理
        </router-link>
        <router-link
          to="/recorder"
          class="px-3 py-1.5 rounded-lg transition-[color,background-color,border-color,box-shadow,transform,opacity] duration-150 text-slate-600 hover:text-slate-950 hover:bg-slate-900/[0.04]"
          :class="{ 'text-slate-950! bg-white/95! font-semibold shadow-[0_1px_2px_rgba(15,23,42,0.06)] ring-1 ring-slate-900/[0.06]': route.path === '/recorder' }"
        >
          轨迹
        </router-link>
        <!-- B003: user self-service token panel (any authenticated session) -->
        <router-link
          v-if="session.hasSession()"
          to="/tokens"
          class="px-3 py-1.5 rounded-lg transition-[color,background-color,border-color,box-shadow,transform,opacity] duration-150 text-slate-600 hover:text-slate-950 hover:bg-slate-900/[0.04]"
          :class="{ 'text-slate-950! bg-white/95! font-semibold shadow-[0_1px_2px_rgba(15,23,42,0.06)] ring-1 ring-slate-900/[0.06]': route.path === '/tokens' }"
        >
          我的 Token
        </router-link>
        <!-- B003: admin user governance (admin role only) -->
        <router-link
          v-if="session.role === 'admin'"
          to="/users"
          class="px-3 py-1.5 rounded-lg transition-[color,background-color,border-color,box-shadow,transform,opacity] duration-150 text-slate-600 hover:text-slate-950 hover:bg-slate-900/[0.04]"
          :class="{ 'text-slate-950! bg-white/95! font-semibold shadow-[0_1px_2px_rgba(15,23,42,0.06)] ring-1 ring-slate-900/[0.06]': route.path === '/users' }"
        >
          用户管理
        </router-link>
      </nav>
    </div>

    <div class="flex items-center gap-2">
      <UiTooltip content="退出网关连接">
        <UiButton
          variant="ghost"
          size="sm"
          class="text-slate-600 hover:text-rose-600 hover:bg-rose-500/10 text-[13px] gap-1.5 font-medium"
          @click="handleLogout"
        >
          <Icons name="lock" size="14" />
          <span>退出</span>
        </UiButton>
      </UiTooltip>
    </div>
  </header>
</template>
