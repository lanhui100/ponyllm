<script setup lang="ts">
import { onMounted } from 'vue';
import UiToast from './components/ui/UiToast.vue';
import ForcePasswordChangeModal from './components/ForcePasswordChangeModal.vue';
import { useSessionStore } from './stores/session';
import { useTheme } from './composables/useTheme';

const session = useSessionStore();
useTheme();

onMounted(async () => {
  if (!session.hasSession()) {
    await session.restoreUserSession();
  }
});
</script>

<template>
  <div class="relative min-h-screen">
    <!-- 克制微光底图层（Warm Pearl / Obsidian Smoked Glass） -->
    <div class="global-gradient-container" aria-hidden="true">
      <div class="ambient-noise-layer" />
    </div>

    <!-- 顶层主内容区 -->
    <div v-if="!(session.hasSession() && session.mustChangePassword)" class="relative z-1 min-h-screen">
      <router-view v-slot="{ Component, route }">
        <Transition name="pony-page" mode="out-in">
          <div :key="route.path" class="pony-route-enter">
            <component :is="Component" />
          </div>
        </Transition>
      </router-view>
    </div>
    <ForcePasswordChangeModal v-else />

    <!-- 全局毛玻璃 Toast 与确认模态 -->
    <UiToast />
  </div>
</template>
