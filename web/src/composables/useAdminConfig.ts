import { ref } from 'vue';
import type {
  OverviewView,
  ProviderView,
  ModelView,
  KeyView,
  KeyTestView,
  ModelTestView,
  QuotaCycleBenchmarkView,
} from '../types/admin';

const QUOTA_FRESH_TTL_MS = 6 * 60 * 60 * 1000;
const quotaProbedAt = new Map<string, number>();

export function markQuotaProbed(keyId: string, atMs = Date.now()): void {
  quotaProbedAt.set(keyId, atMs);
}

export function clearQuotaProbedAt(keyId?: string): void {
  if (keyId) {
    quotaProbedAt.delete(keyId);
  } else {
    quotaProbedAt.clear();
  }
}

export function isQuotaResultFresh(keyId: string, nowMs = Date.now()): boolean {
  const ts = quotaProbedAt.get(keyId);
  if (ts === undefined) return false;
  return nowMs - ts <= QUOTA_FRESH_TTL_MS;
}

export function useAdminConfig() {
  const overview = ref<OverviewView | null>(null);
  const providers = ref<ProviderView[]>([]);
  const models = ref<ModelView[]>([]);
  const keys = ref<KeyView[]>([]);
  const keyTestResults = ref<Record<string, KeyTestView>>({});
  const benchmark = ref<QuotaCycleBenchmarkView | null>(null);
  const loading = ref(false);
  const refreshingQuotas = ref(false);
  const error = ref<string | null>(null);

  async function loadAll() {
    loading.value = true;
    error.value = null;
    try {
      const [ovRes, provRes, modRes, keyRes, benchRes, quotaRes] = await Promise.all([
        fetch('/api/admin/overview', { credentials: 'include' }),
        fetch('/api/admin/providers', { credentials: 'include' }),
        fetch('/api/admin/models', { credentials: 'include' }),
        fetch('/api/admin/keys', { credentials: 'include' }),
        fetch('/api/admin/quota/benchmark', { credentials: 'include' }),
        fetch('/api/admin/quota', { credentials: 'include' }),
      ]);
      if (ovRes.ok) overview.value = await ovRes.json();
      if (provRes.ok) providers.value = await provRes.json();
      if (modRes.ok) models.value = await modRes.json();
      if (keyRes.ok) keys.value = await keyRes.json();
      if (benchRes.ok) benchmark.value = await benchRes.json();
      if (quotaRes.ok) {
        const qData = await quotaRes.json();
        if (qData && typeof qData === 'object' && qData.results) {
          keyTestResults.value = qData.results;
          for (const kId of Object.keys(qData.results)) {
            markQuotaProbed(kId);
          }
        }
      }
    } catch (e) {
      error.value = e instanceof Error ? e.message : '加载网关配置失败';
    } finally {
      loading.value = false;
    }
  }

  async function refreshAntigravityQuotas() {
    refreshingQuotas.value = true;
    try {
      const agKeys = keys.value.filter((k) => k.provider === 'antigravity');
      const updated: Record<string, KeyTestView> = { ...keyTestResults.value };
      await Promise.all(
        agKeys.map(async (k) => {
          const res = await fetch(`/api/admin/keys/${encodeURIComponent(k.id)}/test`, {
            method: 'POST',
            credentials: 'include',
          });
          if (res.ok) {
            updated[k.id] = await res.json();
            markQuotaProbed(k.id);
          }
        })
      );
      keyTestResults.value = updated;
      const keyRes = await fetch('/api/admin/keys', { credentials: 'include' });
      if (keyRes.ok) keys.value = await keyRes.json();
    } finally {
      refreshingQuotas.value = false;
    }
  }

  async function testKey(keyId: string): Promise<KeyTestView | null> {
    const res = await fetch(`/api/admin/keys/${encodeURIComponent(keyId)}/test`, {
      method: 'POST',
      credentials: 'include',
    });
    if (!res.ok) return null;
    const result: KeyTestView = await res.json();
    keyTestResults.value = { ...keyTestResults.value, [keyId]: result };
    markQuotaProbed(keyId);
    return result;
  }

  async function testModel(modelName: string): Promise<ModelTestView | null> {
    const res = await fetch(`/api/admin/models/${encodeURIComponent(modelName)}/test`, {
      method: 'POST',
      credentials: 'include',
    });
    if (!res.ok) return null;
    return res.json();
  }

  async function createModel(payload: Partial<ModelView>): Promise<ModelView> {
    const res = await fetch('/api/admin/models', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      credentials: 'include',
      body: JSON.stringify(payload),
    });
    const data = await res.json();
    if (!res.ok) throw new Error(data?.error?.message || '新增模型失败');
    await loadAll();
    return data;
  }

  async function deleteModel(name: string): Promise<void> {
    const res = await fetch(`/api/admin/models/${encodeURIComponent(name)}`, {
      method: 'DELETE',
      credentials: 'include',
    });
    if (!res.ok) {
      const data = await res.json().catch(() => ({}));
      throw new Error(data?.error?.message || '删除模型失败');
    }
    await loadAll();
  }

  async function createKey(payload: {
    provider: string;
    id: string;
    api_key: string;
    priority?: number;
    weight?: number;
  }): Promise<void> {
    const res = await fetch('/api/admin/keys', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      credentials: 'include',
      body: JSON.stringify(payload),
    });
    if (!res.ok) {
      const data = await res.json().catch(() => ({}));
      throw new Error(data?.error?.message || '新增密钥失败');
    }
    await loadAll();
  }

  async function deleteKey(id: string): Promise<void> {
    const res = await fetch(`/api/admin/keys/${encodeURIComponent(id)}`, {
      method: 'DELETE',
      credentials: 'include',
    });
    if (!res.ok) {
      const data = await res.json().catch(() => ({}));
      throw new Error(data?.error?.message || '删除密钥失败');
    }
    await loadAll();
  }

  return {
    overview,
    providers,
    models,
    keys,
    keyTestResults,
    benchmark,
    loading,
    refreshingQuotas,
    error,
    loadAll,
    refreshAntigravityQuotas,
    testKey,
    testModel,
    createModel,
    deleteModel,
    createKey,
    deleteKey,
  };
}
