<script setup lang="ts">
import NavBar from '../components/NavBar.vue';
import PonyLogo from '../components/ui/PonyLogo.vue';
import UiCard from '../components/ui/UiCard.vue';
</script>

<template>
  <div class="min-h-screen flex flex-col">
    <NavBar />
    <main class="flex-1 flex items-center justify-center px-4 py-12">
      <UiCard class="w-full max-w-md p-8 text-center">
        <div class="flex justify-center mb-4">
          <PonyLogo :size="44" />
        </div>
        <div class="font-mono text-4xl font-bold tracking-tight text-slate-900">404</div>
        <h1 class="mt-2 text-lg font-semibold text-slate-800">页面不存在</h1>
        <p class="mt-1.5 text-sm text-slate-500">
          你访问的地址未匹配到任何控制台视图。
        </p>
        <div class="mt-6">
          <router-link
            to="/dashboard"
            class="inline-flex items-center justify-center h-9 px-4 rounded-lg bg-slate-900 text-white text-sm font-medium hover:bg-slate-800 transition-colors shadow-2xs"
          >
            回 Dashboard
          </router-link>
        </div>
      </UiCard>
    </main>
  </div>
</template>
