<script setup lang="ts">
import { onMounted } from 'vue';
import UiToast from './components/ui/UiToast.vue';
import ForcePasswordChangeModal from './components/ForcePasswordChangeModal.vue';
import { useSessionStore } from './stores/session';

const session = useSessionStore();

onMounted(async () => {
  if (!session.hasSession()) {
    await session.restoreUserSession();
  }
});
</script>

<template>
  <div class="relative min-h-screen">
    <!-- 全局多色彩撞色渐变底图层 (高饱和紧凑撞色：暖日橙/珊瑚橙 + 板岩青/湖水绿) -->
    <div class="global-gradient-container" aria-hidden="true">
      <div class="ambient-orb ambient-orb-orange-main" />
      <div class="ambient-orb ambient-orb-teal-main" />
      <div class="ambient-orb ambient-orb-orange-soft" />
      <div class="ambient-orb ambient-orb-teal-deep" />
      <div class="ambient-noise-layer" />
    </div>

    <!-- 顶层主内容区（保持相对定位以浮于背景光斑之上） -->
    <div v-if="!(session.hasSession() && session.mustChangePassword)" class="relative z-1 min-h-screen">
      <router-view v-slot="{ Component, route }">
        <div :key="route.path" class="pony-route-enter">
          <component :is="Component" />
        </div>
      </router-view>
    </div>
    <ForcePasswordChangeModal v-else />

    <!-- 全局毛玻璃通用 Toast（屏幕右下角）/ 二次确认通知组件（居中模态） -->
    <UiToast />
  </div>
</template>
