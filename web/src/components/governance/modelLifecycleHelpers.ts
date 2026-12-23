import type { ModelView, ModelLivenessView, ModelTestView } from '../../types/admin';

/** 生命周期快捷预设（天）；0 表示永久（清空 expires_at）。 */
export const TTL_PRESETS = [
  { label: '永久', days: 0, testid: 'ttl-preset-permanent' },
  { label: '7天', days: 7, testid: 'ttl-preset-7d' },
  { label: '30天', days: 30, testid: 'ttl-preset-30d' },
  { label: '90天', days: 90, testid: 'ttl-preset-90d' },
] as const;

const RFC3339_RE = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})$/i;

export function computeTtlExpiresAt(days: number): string {
  if (days <= 0) return '';
  const target = new Date(Date.now() + days * 24 * 60 * 60 * 1000);
  return target.toISOString().replace(/\.\d{3}Z$/, 'Z');
}

export function isModelExpired(m: ModelView): boolean {
  if (m.is_expired) return true;
  if (!m.expires_at) return false;
  const ts = Date.parse(m.expires_at);
  return Number.isFinite(ts) && ts <= Date.now();
}

export function modelExpiryLabel(
  m: ModelView,
): { text: string; variant: 'destructive' | 'warning' | 'secondary'; testid: string } | null {
  if (!m.expires_at && !m.is_expired) return null;
  if (isModelExpired(m)) {
    return { text: '已过期', variant: 'destructive', testid: 'model-row-expired' };
  }
  if (!m.expires_at) return null;
  const ts = Date.parse(m.expires_at);
  if (!Number.isFinite(ts)) {
    return { text: `到期 ${m.expires_at.slice(0, 10)}`, variant: 'secondary', testid: 'model-row-expiring' };
  }
  const diffHours = (ts - Date.now()) / (1000 * 60 * 60);
  if (diffHours <= 24) {
    return { text: '24h内过期', variant: 'warning', testid: 'model-row-expiring' };
  }
  const diffDays = Math.ceil(diffHours / 24);
  if (diffDays <= 7) {
    return { text: `${diffDays}天后过期`, variant: 'warning', testid: 'model-row-expiring' };
  }
  return { text: `到期 ${m.expires_at.slice(0, 10)}`, variant: 'secondary', testid: 'model-row-expiring' };
}

export function modelExpiryTooltip(m: ModelView): string {
  const parts: string[] = [];
  if (m.expires_at) parts.push(`到期时间 (UTC): ${m.expires_at}`);
  if (m.lifecycle_note) parts.push(`备注: ${m.lifecycle_note}`);
  if (isModelExpired(m)) parts.push('该模型已从路由与 /v1/models 自动下线，宽限期后将自动清理');
  return parts.join(' | ');
}

export function livenessTooltip(lv: ModelLivenessView): string {
  const parts: string[] = [];
  if (lv.status === 'inactive') {
    parts.push('状态: 失活（探测确认不可用，需人工核查或移除）');
  } else if (lv.status === 'degraded') {
    parts.push('状态: 降级（限流或临时异常）');
  } else if (lv.status === 'healthy') {
    parts.push('状态: 健康');
  }
  if (lv.last_http_status != null) parts.push(`HTTP ${lv.last_http_status}`);
  if (lv.last_error_code) parts.push(`错误码: ${lv.last_error_code}`);
  if (lv.last_error_message) parts.push(`详情: ${lv.last_error_message}`);
  if (lv.consecutive_failures > 0) parts.push(`连续失败: ${lv.consecutive_failures} 次`);
  if (lv.last_latency_ms != null && lv.status === 'healthy') parts.push(`延迟: ${lv.last_latency_ms} ms`);
  if (lv.last_probed_at) {
    parts.push(`最近探测: ${lv.last_probed_at}`);
  } else if (lv.last_live_traffic_at) {
    parts.push(`最近真实流量: ${lv.last_live_traffic_at}`);
  }
  return parts.join(' · ');
}

export function deriveLivenessFromTestResult(
  res: ModelTestView,
  prev: ModelLivenessView | null,
): ModelLivenessView {
  const nowIso = new Date().toISOString().replace(/\.\d{3}Z$/, 'Z');
  if (res.success) {
    return {
      status: 'healthy',
      last_probed_at: nowIso,
      last_live_traffic_at: prev?.last_live_traffic_at ?? null,
      last_ok_at: nowIso,
      last_latency_ms: res.latency_ms,
      last_http_status: res.http_status ?? 200,
      last_error_code: null,
      last_error_message: null,
      consecutive_failures: 0,
    };
  }
  const isRateLimited = res.http_status === 429 || res.error_code === 'rate_limited';
  if (isRateLimited) {
    return {
      status: 'degraded',
      last_probed_at: nowIso,
      last_live_traffic_at: prev?.last_live_traffic_at ?? null,
      last_ok_at: prev?.last_ok_at ?? null,
      last_latency_ms: res.latency_ms,
      last_http_status: res.http_status ?? 429,
      last_error_code: res.error_code ?? 'rate_limited',
      last_error_message: res.message,
      consecutive_failures: prev?.consecutive_failures ?? 0,
    };
  }
  const hardHttp =
    res.http_status === 401 ||
    res.http_status === 402 ||
    res.http_status === 403 ||
    res.http_status === 404 ||
    res.http_status === 410;
  const hardCode =
    res.error_code === 'model_not_found' ||
    res.error_code === 'unauthorized' ||
    res.error_code === 'geo_blocked' ||
    res.error_code === 'no_credentials' ||
    res.error_code === 'invalid_credential';
  const nextFailures = (prev?.consecutive_failures ?? 0) + 1;
  return {
    status: hardHttp || hardCode || nextFailures >= 2 ? 'inactive' : 'degraded',
    last_probed_at: nowIso,
    last_live_traffic_at: prev?.last_live_traffic_at ?? null,
    last_ok_at: prev?.last_ok_at ?? null,
    last_latency_ms: res.latency_ms,
    last_http_status: res.http_status ?? null,
    last_error_code: res.error_code ?? 'probe_failed',
    last_error_message: res.message,
    consecutive_failures: nextFailures,
  };
}

export function buildLifecycleSubmitFields(params: {
  expiresAt: string;
  lifecycleNote: string;
  isEditing: boolean;
  originalExpiresAt: string;
  originalLifecycleNote: string;
}): { error?: string; fields: { expires_at?: string; lifecycle_note?: string } } {
  const trimmedExpiresAt = params.expiresAt.trim();
  const trimmedLifecycleNote = params.lifecycleNote.trim();
  const expiresChanged = !params.isEditing || trimmedExpiresAt !== params.originalExpiresAt;
  const noteChanged = !params.isEditing || trimmedLifecycleNote !== params.originalLifecycleNote;

  if (trimmedLifecycleNote.length > 512) {
    return { error: '生命周期备注不能超过 512 个字符', fields: {} };
  }

  const fields: { expires_at?: string; lifecycle_note?: string } = {};
  if (trimmedExpiresAt && expiresChanged) {
    const parsedMs = Date.parse(trimmedExpiresAt);
    if (!RFC3339_RE.test(trimmedExpiresAt) || !Number.isFinite(parsedMs)) {
      return { error: '过期时间格式无效，请使用 RFC 3339 格式（如 2027-01-31T00:00:00Z）', fields: {} };
    }
    if (parsedMs <= Date.now()) {
      return { error: '过期时间必须晚于当前时间', fields: {} };
    }
    fields.expires_at = trimmedExpiresAt;
  } else if (params.isEditing && !trimmedExpiresAt && params.originalExpiresAt) {
    fields.expires_at = '';
  }

  if (trimmedLifecycleNote && noteChanged) {
    fields.lifecycle_note = trimmedLifecycleNote;
  } else if (params.isEditing && !trimmedLifecycleNote && params.originalLifecycleNote) {
    fields.lifecycle_note = '';
  }

  return { fields };
}
