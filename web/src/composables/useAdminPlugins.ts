import { ref } from 'vue';
import { adminApi } from '../lib/adminApi';
import { isUnauthorized } from '../lib/alova';
import type {
  AdminPluginView,
  PluginHealthView,
  RegisterExternalPluginPayload,
} from '../types/admin';

export function useAdminPlugins() {
  const plugins = ref<AdminPluginView[]>([]);
  const loading = ref(false);
  const error = ref<string | null>(null);
  const registering = ref(false);
  const probingIds = ref<Set<string>>(new Set());
  const togglingIds = ref<Set<string>>(new Set());
  const deletingIds = ref<Set<string>>(new Set());

  /** Monotonic epoch guard so stale GET responses never overwrite newer mutation results. */
  let stateEpoch = 0;
  /** Separate fetch sequence so in-flight mutations never strand `loading = true`. */
  let fetchSeq = 0;

  async function fetchPlugins(): Promise<void> {
    const reqEpoch = ++stateEpoch;
    const reqFetchSeq = ++fetchSeq;
    loading.value = true;
    error.value = null;
    try {
      const res = await adminApi.getPlugins().send();
      if (reqEpoch !== stateEpoch) {
        return;
      }
      plugins.value = Array.isArray(res?.plugins) ? res.plugins : [];
    } catch (err) {
      if (isUnauthorized(err)) {
        return;
      }
      if (reqEpoch === stateEpoch) {
        error.value = err instanceof Error ? err.message : '加载插件列表失败';
      }
    } finally {
      if (reqFetchSeq === fetchSeq) {
        loading.value = false;
      }
    }
  }

  async function registerExternalPlugin(
    payload: RegisterExternalPluginPayload,
  ): Promise<AdminPluginView> {
    registering.value = true;
    try {
      const created = await adminApi.registerPlugin(payload).send();
      stateEpoch += 1;
      const idx = plugins.value.findIndex((p) => p.manifest.id === created.manifest.id);
      if (idx >= 0) {
        plugins.value.splice(idx, 1, created);
      } else {
        plugins.value.push(created);
        plugins.value.sort((a, b) => a.manifest.id.localeCompare(b.manifest.id));
      }
      return created;
    } finally {
      registering.value = false;
    }
  }

  async function togglePluginEnabled(id: string, enabled: boolean): Promise<AdminPluginView> {
    const next = new Set(togglingIds.value);
    next.add(id);
    togglingIds.value = next;
    try {
      const updated = await adminApi.togglePlugin(id, { enabled }).send();
      stateEpoch += 1;
      const idx = plugins.value.findIndex((p) => p.manifest.id === id);
      if (idx >= 0) {
        plugins.value.splice(idx, 1, updated);
      }
      return updated;
    } finally {
      const after = new Set(togglingIds.value);
      after.delete(id);
      togglingIds.value = after;
    }
  }

  async function unregisterExternalPlugin(id: string): Promise<void> {
    const next = new Set(deletingIds.value);
    next.add(id);
    deletingIds.value = next;
    try {
      await adminApi.deletePlugin(id).send();
      stateEpoch += 1;
      plugins.value = plugins.value.filter((p) => p.manifest.id !== id);
    } finally {
      const after = new Set(deletingIds.value);
      after.delete(id);
      deletingIds.value = after;
    }
  }

  async function probeHealth(id: string): Promise<PluginHealthView> {
    const next = new Set(probingIds.value);
    next.add(id);
    probingIds.value = next;
    try {
      const health = await adminApi.probePluginHealth(id).send();
      stateEpoch += 1;
      const idx = plugins.value.findIndex((p) => p.manifest.id === id);
      if (idx >= 0) {
        plugins.value[idx] = { ...plugins.value[idx], health };
      }
      return health;
    } finally {
      const after = new Set(probingIds.value);
      after.delete(id);
      probingIds.value = after;
    }
  }

  return {
    plugins,
    loading,
    error,
    registering,
    probingIds,
    togglingIds,
    deletingIds,
    fetchPlugins,
    registerExternalPlugin,
    togglePluginEnabled,
    unregisterExternalPlugin,
    probeHealth,
  };
}
