<script setup lang="ts">
import NavBar from '../components/NavBar.vue';
import BrandLogo from '../components/ui/BrandLogo.vue';
import UiCard from '../components/ui/UiCard.vue';
</script>

<template>
  <div class="min-h-screen flex flex-col">
    <NavBar />
    <main class="flex-1 flex items-center justify-center px-4 py-12">
      <UiCard class="w-full max-w-md p-8 text-center">
        <div class="flex justify-center mb-4">
          <BrandLogo :size="44" />
        </div>
        <div class="font-mono tabular-nums text-4xl font-bold tracking-tight text-[var(--text-primary)]">404</div>
        <h1 class="mt-2 text-lg font-semibold text-[var(--text-primary)]">页面不存在</h1>
        <p class="mt-1.5 text-sm text-[var(--text-secondary)]">
          你访问的地址未匹配到任何控制台视图。
        </p>
        <div class="mt-6">
          <router-link
            to="/dashboard"
            class="inline-flex items-center justify-center min-h-11 sm:min-h-9 h-11 sm:h-9 px-4 rounded-xl bg-[var(--action-primary-bg)] text-[var(--action-primary-fg)] text-sm font-medium hover:opacity-90 transition-opacity shadow-2xs focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-[var(--accent-primary)]"
          >
            回 Dashboard
          </router-link>
        </div>
      </UiCard>
    </main>
  </div>
</template>
