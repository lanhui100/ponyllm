<script setup lang="ts">
import { ref, computed, onMounted } from 'vue';
import { useRouter } from 'vue-router';
import NavBar from '../components/NavBar.vue';
import DashboardSkeleton from '../components/DashboardSkeleton.vue';
import GatewayStatusBar from '../components/GatewayStatusBar.vue';
import MetricCards from '../components/MetricCards.vue';
import AntigravityPoolCard from '../components/AntigravityPoolCard.vue';
import TrendCharts from '../components/TrendCharts.vue';
import ProviderMatrix from '../components/ProviderMatrix.vue';
import { useTelemetry } from '../composables/useTelemetry';
import { useAdminConfig } from '../composables/useAdminConfig';
import { useSessionStore } from '../stores/session';
import { useToastStore } from '../stores/toast';

const router = useRouter();
const session = useSessionStore();
const toast = useToastStore();
const telemetry = useTelemetry();
const admin = useAdminConfig();

const range = ref<'24h' | '7d' | '30d' | 'all'>('24h');
const initialLoading = ref(true);

const antigravityKeys = computed(() =>
  admin.keys.value.filter((k) => k.provider === 'antigravity')
);

async function handleRangeChange(nextRange: '24h' | '7d' | '30d' | 'all') {
  range.value = nextRange;
  try {
    await telemetry.fetchTimeseries(nextRange);
  } catch {
    toast.error('切换统计周期失败');
  }
}

async function handleRefreshQuotas() {
  try {
    await admin.refreshAntigravityQuotas();
    toast.success('已完成 Antigravity 算力池配额刷新');
  } catch {
    toast.error('刷新配额失败');
  }
}

onMounted(async () => {
  try {
    await Promise.all([telemetry.loadDashboard(range.value), admin.loadAll()]);
  } finally {
    initialLoading.value = false;
  }
});
</script>

<template>
  <div class="min-h-screen flex flex-col">
    <NavBar />

    <main class="max-w-7xl w-full mx-auto px-4 sm:px-6 lg:px-8 py-6 flex-1">
      <DashboardSkeleton v-if="initialLoading" />

      <template v-else>
        <GatewayStatusBar
          :overview="admin.overview.value"
          :slots="telemetry.connectivity.value?.gateway ?? []"
        />

        <MetricCards
          :metrics="telemetry.metrics.value"
          :range="range"
          :history-data="telemetry.history.value"
          :loading="telemetry.historyLoading.value"
          @update:range="handleRangeChange"
        />

        <AntigravityPoolCard
          v-if="antigravityKeys.length > 0"
          :keys="antigravityKeys"
          :key-test-results="admin.keyTestResults.value"
          :benchmark="admin.benchmark.value"
          :is-refreshing="admin.refreshingQuotas.value"
          :admin-write-enabled="session.adminWriteEnabled"
          @refresh-quotas="handleRefreshQuotas"
          @cooldown-expired="admin.loadAll()"
          @navigate-governance="router.push('/governance')"
        />

        <TrendCharts :history="telemetry.history.value" />

        <ProviderMatrix
          :providers="telemetry.metrics.value?.providers ?? null"
          :connectivity="telemetry.connectivity.value?.providers ?? null"
        />
      </template>
    </main>
  </div>
</template>
