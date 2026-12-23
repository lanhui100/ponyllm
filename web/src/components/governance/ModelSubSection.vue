<script setup lang="ts">
import { ref, reactive, computed, watch, onMounted, getCurrentInstance } from 'vue';
import type { ModelView, ModelLivenessView, ModelTestView, CreateModelPayload, UpdateModelPayload, PricingMode, PricingPeriod } from '../../types/admin';
import { adminApi } from '../../lib/adminApi';
import { isUnauthorized, isAdminWriteDisabled } from '../../lib/alova';
import Icons from '../ui/Icons.vue';
import UiButton from '../ui/UiButton.vue';
import UiBadge from '../ui/UiBadge.vue';
import UiTooltip from '../ui/UiTooltip.vue';
import UiCollapsible from '../ui/UiCollapsible.vue';
import ThinkingEffortSelect from './ThinkingEffortSelect.vue';
import ThinkingEffortMapEditor from './ThinkingEffortMapEditor.vue';
import UpstreamModelPicker from './UpstreamModelPicker.vue';
import HourRangePicker from './HourRangePicker.vue';
import { formatTierLabel, formatContextWindow } from '../../utils/format';
import {
  emptyRateLimits,
  parseOptionalNumber,
  parsePositiveInt,
  buildRateLimitsPayload,
} from './modelFormHelpers';
import type { EditablePricingPeriod, EditableRateLimits } from './modelFormHelpers';
import { toast } from '../../composables/useToast';

const props = defineProps<{
  providerName: string;
  models: ModelView[];
  adminWriteEnabled: boolean;
  defaultExpanded?: boolean;
  defaultProxy?: string;
  onDeleteModel?: (name: string, provider?: string) => Promise<void>;
  /** 批量添加执行器（由视图层注入，内部复用带版本控制的 saveModel 循环）。 */
  onBatchCreate?: (
    provider: string,
    ids: string[],
    onProgress: (done: number, total: number) => void,
  ) => Promise<{ added: number; skipped: number; failed: number }>;
  /** 模型新增的可等待执行器（优先于 create 事件，供需要捕获失败的调用方注入）。 */
  onCreateModel?: (payload: CreateModelPayload) => Promise<void>;
  /** 模型更新的可等待执行器（优先于 update 事件，供需要捕获失败的调用方注入）。 */
  onUpdateModel?: (name: string, payload: UpdateModelPayload) => Promise<void>;
}>();

const emit = defineEmits<{
  (e: 'create', payload: CreateModelPayload): Promise<void>;
  (e: 'update', name: string, payload: UpdateModelPayload): Promise<void>;
  (e: 'delete', name: string): Promise<void>;
  (e: 'notice', message: string): void;
  (e: 'tested', name: string): void;
}>();

type CreateModelHandler = (payload: CreateModelPayload) => Promise<void> | void;
type UpdateModelHandler = (name: string, payload: UpdateModelPayload) => Promise<void> | void;

const instance = getCurrentInstance();

/**
 * 取出 vnode 上真实挂载的事件监听器。
 *
 * Vue 的 `emit()` 恒返回 void，`await emit('update', ...)` 等于没等：父层 async 处理函数
 * （GovernanceView.editModel → runWithConflictCheck → PUT /api/admin/models/{name}）的
 * Promise 无人 await，412/403/网络失败只会变成一个 rejected Promise —— save() 的
 * try/catch 捕不到，cancelForm() 仍无条件执行，表单静默收起、错误不进 formError。
 *
 * 直接调用监听器并 await 其返回值，失败才能被同一个 try/catch 捕获。
 * 仅支持单个函数监听器（数组形式 `v-on:update="[a, b]"` 等价于 emit 的多播语义，
 * 无法汇总单个返回值，此时退回 emit 保持原行为）。
 */
function eventHandler(key: 'onCreate' | 'onUpdate'): ((...args: never[]) => unknown) | undefined {
  const raw = instance?.vnode.props?.[key];
  return typeof raw === 'function' ? (raw as (...args: never[]) => unknown) : undefined;
}

const isExpanded = ref(props.defaultExpanded ?? false);

const MODEL_TIERS = [
  { value: 'Smart', label: '主力 (Standard)' },
  { value: 'Large', label: '旗舰 (Flagship)' },
  { value: 'Fast', label: '轻量 (Light)' },
] as const;

const CONTEXT_PRESETS = ['256k', '512k', '1m'] as const;

const PROTOCOL_OPTIONS = [
  { value: 'chat', label: 'OpenAI Chat' },
  { value: 'messages', label: 'Anthropic Messages' },
  { value: 'responses', label: 'OpenAI Responses' },
] as const;

/** 模型"走代理"开关打开时的默认代理地址（本机 pproxy 出海代理，与 /api/admin/proxy/status 探测一致）。 */
const DEFAULT_MODEL_PROXY = 'http://127.0.0.1:8899';

/** 动态探测到的网关出口代理地址。 */
const probedProxyUrl = ref<string>('');

onMounted(() => {
  adminApi.getProxyStatus().send().then((res) => {
    if (res && res.proxy_url) {
      probedProxyUrl.value = res.proxy_url;
    }
  }).catch(() => {});
});

/** 计算有效回退代理地址：优先 props.defaultProxy，其次探测到的网关 proxy_url，最后降级为 DEFAULT_MODEL_PROXY。 */
function resolveDefaultProxy(): string {
  if (props.defaultProxy && props.defaultProxy.trim()) {
    return props.defaultProxy.trim();
  }
  if (probedProxyUrl.value && probedProxyUrl.value.trim()) {
    return probedProxyUrl.value.trim();
  }
  return DEFAULT_MODEL_PROXY;
}

const MODALITIES = [
  { id: 'text', icon: 'file-text' as const, label: '文本' },
  { id: 'image', icon: 'image' as const, label: '图片' },
  { id: 'video', icon: 'video' as const, label: '视频' },
  { id: 'audio', icon: 'mic' as const, label: '音频' },
] as const;

const isAdding = ref(false);
const editingModelName = ref<string | null>(null);
const submitting = ref(false);
const formError = ref<string | null>(null);
const showAdvanced = ref(false);
const isCustomContext = ref(false);

/** 清除已配置的短窗限额（提交 rate_limits=null）。 */
function clearRateLimits() {
  form.value.rate_limits = emptyRateLimits();
  rateLimitsCleared.value = true;
}

const form = ref({
  name: '',
  display_name: '',
  tier: 'Smart',
  context_window: '256k',
  max_output: '128k',
  thinking_default: 'High',
  thinking_efforts: null as Record<string, string> | null,
  input_types: ['text', 'image'] as string[],
  output_types: ['text'] as string[],
  protocol: '',
  base_url: '',
  proxy: '',
  temperature: '',
  top_p: '',
  priority: '',
  pricing_mode: 'uniform' as PricingMode,
  input_price: '',
  cached_price: '',
  output_price: '',
  pricing_periods: [] as EditablePricingPeriod[],
  rate_limits: emptyRateLimits(),
  expires_at: '',
  lifecycle_note: '',
});

/** 用户显式清除短窗限额（提交 rate_limits=null）；false=未清除（缺省不改动既有值）。 */
const rateLimitsCleared = ref(false);
/** 编辑打开时原始的 expires_at / lifecycle_note，用于区分“未修改”与“显式清空”。 */
const originalExpiresAt = ref('');
const originalLifecycleNote = ref('');

/** 生命周期快捷预设（天）；0 表示永久（清空 expires_at）。 */
const TTL_PRESETS = [
  { label: '永久', days: 0, testid: 'ttl-preset-permanent' },
  { label: '7天', days: 7, testid: 'ttl-preset-7d' },
  { label: '30天', days: 30, testid: 'ttl-preset-30d' },
  { label: '90天', days: 90, testid: 'ttl-preset-90d' },
] as const;

function applyTtlPreset(days: number) {
  if (days <= 0) {
    form.value.expires_at = '';
    return;
  }
  const target = new Date(Date.now() + days * 24 * 60 * 60 * 1000);
  form.value.expires_at = target.toISOString().replace(/\.\d{3}Z$/, 'Z');
}

/** 本地拨测即时覆盖状态（点击“测试可用性”后不等父级刷新即更新行内徽标）。 */
const localLivenessOverrides = reactive<Record<string, ModelLivenessView>>({});

/** 模型列表筛选：全部 / 仅失活 / 限时或已过期。 */
const modelFilter = ref<'all' | 'inactive' | 'expiring'>('all');

function effectiveLiveness(m: ModelView): ModelLivenessView | null {
  return localLivenessOverrides[m.name] ?? m.liveness ?? null;
}

function isModelExpired(m: ModelView): boolean {
  if (m.is_expired) return true;
  if (!m.expires_at) return false;
  const ts = Date.parse(m.expires_at);
  return Number.isFinite(ts) && ts <= Date.now();
}

function modelExpiryLabel(m: ModelView): { text: string; variant: 'destructive' | 'warning' | 'secondary'; testid: string } | null {
  if (!m.expires_at && !m.is_expired) return null;
  if (isModelExpired(m)) {
    return { text: '已过期', variant: 'destructive', testid: 'model-row-expired' };
  }
  if (!m.expires_at) return null;
  const ts = Date.parse(m.expires_at);
  if (!Number.isFinite(ts)) {
    return { text: `到期 ${m.expires_at.slice(0, 10)}`, variant: 'secondary', testid: 'model-row-expiring' };
  }
  const diffMs = ts - Date.now();
  const diffHours = diffMs / (1000 * 60 * 60);
  if (diffHours <= 24) {
    return { text: '24h内过期', variant: 'warning', testid: 'model-row-expiring' };
  }
  const diffDays = Math.ceil(diffHours / 24);
  if (diffDays <= 7) {
    return { text: `${diffDays}天后过期`, variant: 'warning', testid: 'model-row-expiring' };
  }
  return { text: `到期 ${m.expires_at.slice(0, 10)}`, variant: 'secondary', testid: 'model-row-expiring' };
}

function modelExpiryTooltip(m: ModelView): string {
  const parts: string[] = [];
  if (m.expires_at) {
    parts.push(`到期时间 (UTC): ${m.expires_at}`);
  }
  if (m.lifecycle_note) {
    parts.push(`备注: ${m.lifecycle_note}`);
  }
  if (isModelExpired(m)) {
    parts.push('该模型已从路由与 /v1/models 自动下线，宽限期后将自动清理');
  }
  return parts.join(' | ');
}

function livenessTooltip(lv: ModelLivenessView): string {
  const parts: string[] = [];
  if (lv.status === 'inactive') {
    parts.push('状态: 失活（探测确认不可用，需人工核查或移除）');
  } else if (lv.status === 'degraded') {
    parts.push('状态: 降级（限流或临时异常）');
  } else if (lv.status === 'healthy') {
    parts.push('状态: 健康');
  }
  if (lv.last_http_status != null) {
    parts.push(`HTTP ${lv.last_http_status}`);
  }
  if (lv.last_error_code) {
    parts.push(`错误码: ${lv.last_error_code}`);
  }
  if (lv.last_error_message) {
    parts.push(`详情: ${lv.last_error_message}`);
  }
  if (lv.consecutive_failures > 0) {
    parts.push(`连续失败: ${lv.consecutive_failures} 次`);
  }
  if (lv.last_latency_ms != null && lv.status === 'healthy') {
    parts.push(`延迟: ${lv.last_latency_ms} ms`);
  }
  if (lv.last_probed_at) {
    parts.push(`最近探测: ${lv.last_probed_at}`);
  } else if (lv.last_live_traffic_at) {
    parts.push(`最近真实流量: ${lv.last_live_traffic_at}`);
  }
  return parts.join(' · ');
}

function deriveLivenessFromTestResult(res: ModelTestView, prev: ModelLivenessView | null): ModelLivenessView {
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

const inactiveCount = computed(() =>
  props.models.filter((m) => effectiveLiveness(m)?.status === 'inactive').length,
);

const expiringOrExpiredCount = computed(() =>
  props.models.filter((m) => Boolean(m.expires_at) || isModelExpired(m)).length,
);

watch([inactiveCount, expiringOrExpiredCount], ([inact, exp]) => {
  if (modelFilter.value === 'inactive' && inact === 0) {
    modelFilter.value = 'all';
  } else if (modelFilter.value === 'expiring' && exp === 0) {
    modelFilter.value = 'all';
  }
});

watch(
  () => props.models,
  (models) => {
    const names = new Set(models.map((m) => m.name));
    for (const key of Object.keys(localLivenessOverrides)) {
      if (!names.has(key)) {
        delete localLivenessOverrides[key];
      }
    }
    for (const m of models) {
      const local = localLivenessOverrides[m.name];
      if (!local || !m.liveness) continue;
      const serverTs = Date.parse(m.liveness.last_probed_at || m.liveness.last_live_traffic_at || '');
      const localTs = Date.parse(local.last_probed_at || '');
      if (Number.isFinite(serverTs) && (!Number.isFinite(localTs) || serverTs >= localTs)) {
        delete localLivenessOverrides[m.name];
      }
    }
  },
  { deep: false },
);

const filteredModels = computed(() => {
  if (modelFilter.value === 'inactive' && inactiveCount.value > 0) {
    return props.models.filter((m) => effectiveLiveness(m)?.status === 'inactive');
  }
  if (modelFilter.value === 'expiring' && expiringOrExpiredCount.value > 0) {
    return props.models.filter((m) => Boolean(m.expires_at) || isModelExpired(m));
  }
  return props.models;
});

/** 模型"走代理"开关：开=form.proxy 非空（经代理拨上游），关=直连/继承服务商。 */
const proxyEnabled = computed({
  get: () => form.value.proxy.trim() !== '',
  set: (checked: boolean) => {
    form.value.proxy = checked ? (form.value.proxy.trim() || resolveDefaultProxy()) : '';
  },
});

function addPricingPeriod() {
  form.value.pricing_periods.push({
    name: '',
    start_time: '08:00',
    end_time: '24:00',
    input_price: '',
    cached_price: '',
    output_price: '',
    include_weekends: false,
  });
}

function removePricingPeriod(index: number) {
  form.value.pricing_periods.splice(index, 1);
}

const pickerOpen = ref(false);
const pickerModels = ref<{ id: string }[]>([]);
const pickerLoading = ref(false);
const batchSubmitting = ref(false);
const batchProgress = ref<string | null>(null);

function normalizeTier(tier?: string | null): 'Smart' | 'Large' | 'Fast' {
  if (!tier) return 'Smart';
  const t = tier.toLowerCase().trim();
  switch (t) {
    case 'fast':
    case 'light':
    case 'l':
      return 'Fast';
    case 'large':
    case 'flagship':
    case 'f':
      return 'Large';
    case 'smart':
    case 'standard':
    case 's':
    default:
      return 'Smart';
  }
}

function isModelFree(model: ModelView): boolean {
  if (model.name.toLowerCase().endsWith('-free')) return true;
  if (model.pricing_mode === 'peak_valley' && model.pricing_periods && model.pricing_periods.length > 0) {
    return model.pricing_periods.every(
      (p) =>
        Math.abs(Number(p.input_price || 0)) < 1e-6 &&
        Math.abs(Number(p.cached_price || 0)) < 1e-6 &&
        Math.abs(Number(p.output_price || 0)) < 1e-6
    );
  }
  return (
    model.input_price != null &&
    Math.abs(model.input_price) < 1e-6 &&
    (model.cached_price == null || Math.abs(model.cached_price) < 1e-6) &&
    (model.output_price == null || Math.abs(model.output_price) < 1e-6)
  );
}

function normalizeProtocol(proto?: string | null): string {
  if (!proto) return '';
  const lower = proto.toLowerCase();
  if (lower === 'anthropic' || lower === 'claude' || lower === 'messages') return 'messages';
  if (lower === 'chat' || lower === 'openai') return 'chat';
  if (lower === 'responses') return 'responses';
  return proto;
}

function selectProtocol(p: string) {
  if (form.value.protocol === p) {
    form.value.protocol = '';
  } else {
    form.value.protocol = p;
  }
}

function getModalityIcon(mod: string): 'file-text' | 'image' | 'video' | 'mic' | 'sparkles' {
  switch (mod) {
    case 'text': return 'file-text';
    case 'image': return 'image';
    case 'video': return 'video';
    case 'audio': return 'mic';
    default: return 'sparkles';
  }
}

function getModalityName(mod: string): string {
  switch (mod.toLowerCase()) {
    case 'text': return '文本';
    case 'image': return '图像';
    case 'video': return '视频';
    case 'audio': return '音频';
    default: return mod;
  }
}

function openAddInline() {
  editingModelName.value = null;
  form.value = {
    name: '',
    display_name: '',
    tier: 'Smart',
    context_window: '256k',
    max_output: '128k',
    thinking_default: 'High',
    thinking_efforts: null as Record<string, string> | null,
    input_types: ['text', 'image'],
    output_types: ['text'],
    protocol: '',
    base_url: '',
    proxy: '',
    temperature: '',
    top_p: '',
    priority: '',
    pricing_mode: 'uniform',
    input_price: '',
    cached_price: '',
    output_price: '',
    pricing_periods: [],
    rate_limits: emptyRateLimits(),
    expires_at: '',
    lifecycle_note: '',
  };
  originalExpiresAt.value = '';
  originalLifecycleNote.value = '';
  isCustomContext.value = false;
  formError.value = null;
  showAdvanced.value = false;
  isExpanded.value = true;
  isAdding.value = true;
  rateLimitsCleared.value = false;
}

function openEditInline(model: ModelView) {
  isAdding.value = false;
  isExpanded.value = true;
  editingModelName.value = model.name;
  const cw = model.context_window || '256k';
  const isPreset = (CONTEXT_PRESETS as readonly string[]).includes(cw.toLowerCase());
  isCustomContext.value = !isPreset;

  const periods: EditablePricingPeriod[] = (model.pricing_periods || []).map((p) => ({
    name: p.name || '',
    start_time: p.start_time,
    end_time: p.end_time,
    input_price: String(p.input_price),
    cached_price: String(p.cached_price),
    output_price: String(p.output_price),
    include_weekends: Boolean(p.include_weekends),
  }));

  const rl = model.rate_limits;
  const rateLimits: EditableRateLimits = {
    rpm: rl && rl.rpm != null ? String(rl.rpm) : '',
    tpm: rl && rl.tpm != null ? String(rl.tpm) : '',
    window_secs: rl && rl.window_secs != null ? String(rl.window_secs) : '',
    concurrency: rl && rl.concurrency != null ? String(rl.concurrency) : '',
    // 未显式配置时按后端默认 true 回显。
    count_cached: rl && rl.count_cached != null ? Boolean(rl.count_cached) : true,
  };
  rateLimitsCleared.value = false;

  form.value = {
    name: model.name,
    display_name: model.display_name || '',
    tier: normalizeTier(model.tier),
    context_window: cw,
    max_output: model.max_output || '128k',
    thinking_default: model.thinking_default || 'High',
    thinking_efforts: model.thinking_efforts ? { ...model.thinking_efforts } : null,
    input_types: model.input_types && model.input_types.length > 0 ? [...model.input_types] : ['text'],
    output_types: model.output_types && model.output_types.length > 0 ? [...model.output_types] : ['text'],
    protocol: normalizeProtocol(model.protocol),
    base_url: model.base_url || '',
    proxy: model.proxy || '',
    temperature: model.temperature != null ? String(model.temperature) : '',
    top_p: model.top_p != null ? String(model.top_p) : '',
    priority: model.priority != null ? String(model.priority) : '',
    pricing_mode: (model.pricing_mode as PricingMode) || 'uniform',
    input_price: model.input_price != null ? String(model.input_price) : '',
    cached_price: model.cached_price != null ? String(model.cached_price) : '',
    output_price: model.output_price != null ? String(model.output_price) : '',
    pricing_periods: periods,
    rate_limits: rateLimits,
    expires_at: model.expires_at || '',
    lifecycle_note: model.lifecycle_note || '',
  };
  originalExpiresAt.value = model.expires_at || '';
  originalLifecycleNote.value = model.lifecycle_note || '';
  formError.value = null;
  showAdvanced.value = Boolean(
    model.protocol ||
      model.base_url ||
      model.proxy ||
      model.display_name ||
      model.temperature != null ||
      model.top_p != null ||
      model.priority != null ||
      model.pricing_mode === 'peak_valley' ||
      model.input_price != null ||
      model.cached_price != null ||
      model.output_price != null ||
      model.expires_at ||
      model.lifecycle_note ||
      (rl && (rl.rpm != null || rl.tpm != null || rl.window_secs != null || rl.concurrency != null || rl.count_cached != null)),
  );
}

/** 添加入口：优先拉取该提供商上游模型名单弹窗多选；无接口则 toast 回退手输。 */
async function handleAddClick() {
  if (!props.adminWriteEnabled || isAdding.value) return;
  pickerLoading.value = true;
  try {
    const view = await adminApi.getUpstreamModels(props.providerName).send();
    const ids = (view.models ?? []).map((m) => m.id).filter(Boolean);
    if (ids.length > 0) {
      pickerModels.value = ids.map((id) => ({ id }));
      isExpanded.value = true;
      pickerOpen.value = true;
      return;
    }
    emit('notice', '该提供商未返回模型名单，请手动添加');
    openAddInline();
  } catch {
    emit('notice', '该提供商未提供模型列表接口，请手动添加');
    openAddInline();
  } finally {
    pickerLoading.value = false;
  }
}

async function handlePickerConfirm(ids: string[]) {
  if (!props.onBatchCreate || batchSubmitting.value) return;
  batchSubmitting.value = true;
  batchProgress.value = `添加中 0/${ids.length}`;
  try {
    const summary = await props.onBatchCreate(props.providerName, ids, (done, total) => {
      batchProgress.value = `添加中 ${done}/${total}`;
    });
    const parts = [`已添加 ${summary.added} 个`];
    if (summary.skipped > 0) parts.push(`跳过 ${summary.skipped} 个（已存在）`);
    if (summary.failed > 0) parts.push(`失败 ${summary.failed} 个`);
    emit('notice', parts.join('，'));
  } catch {
    emit('notice', '批量添加失败，请重试');
  } finally {
    batchSubmitting.value = false;
    batchProgress.value = null;
    pickerOpen.value = false;
  }
}

function cancelForm() {
  isAdding.value = false;
  editingModelName.value = null;
  formError.value = null;
  rateLimitsCleared.value = false;
}

function setContextPreset(preset: string) {
  isCustomContext.value = false;
  form.value.context_window = preset;
}

function selectCustomContext() {
  isCustomContext.value = true;
}

function toggleInputModality(mod: string) {
  const idx = form.value.input_types.indexOf(mod);
  if (idx >= 0) {
    if (form.value.input_types.length > 1) {
      form.value.input_types.splice(idx, 1);
    }
  } else {
    form.value.input_types.push(mod);
  }
}

function toggleOutputModality(mod: string) {
  const idx = form.value.output_types.indexOf(mod);
  if (idx >= 0) {
    if (form.value.output_types.length > 1) {
      form.value.output_types.splice(idx, 1);
    }
  } else {
    form.value.output_types.push(mod);
  }
}

async function handleSubmit() {
  if (!props.adminWriteEnabled) return;
  const name = form.value.name.trim();
  if (!name) {
    formError.value = '请输入模型名称';
    return;
  }

  submitting.value = true;
  formError.value = null;
  try {
    const temperature = parseOptionalNumber(form.value.temperature);
    const topP = parseOptionalNumber(form.value.top_p);
    const inputPrice = parseOptionalNumber(form.value.input_price);
    const cachedPrice = parseOptionalNumber(form.value.cached_price);
    const outputPrice = parseOptionalNumber(form.value.output_price);
    const priority = parseOptionalNumber(form.value.priority);
    if (
      temperature !== undefined && !Number.isFinite(temperature) ||
      topP !== undefined && !Number.isFinite(topP) ||
      inputPrice !== undefined && !Number.isFinite(inputPrice) ||
      cachedPrice !== undefined && !Number.isFinite(cachedPrice) ||
      outputPrice !== undefined && !Number.isFinite(outputPrice)
    ) {
      formError.value = '高级参数中的数字格式不正确，请输入合法数值或留空';
      submitting.value = false;
      return;
    }
    if (priority !== undefined && (!Number.isInteger(priority) || priority < 0)) {
      formError.value = '路由优先级必须为非负整数，或留空表示无偏好';
      submitting.value = false;
      return;
    }
    const rateLimits = buildRateLimitsPayload(form.value.rate_limits);
    if (rateLimits === undefined && (
      form.value.rate_limits.rpm.trim() ||
      form.value.rate_limits.tpm.trim() ||
      form.value.rate_limits.window_secs.trim() ||
      form.value.rate_limits.concurrency.trim()
    )) {
      formError.value = '频率限额中的数值必须为 >= 1 的整数（RPM/TPM/窗口秒数/并发），或留空表示未配置';
      submitting.value = false;
      return;
    }
    let validPeriods: PricingPeriod[] = [];
    for (const p of form.value.pricing_periods) {
      const inP = parseOptionalNumber(p.input_price) ?? 0;
      const caP = parseOptionalNumber(p.cached_price) ?? 0;
      const outP = parseOptionalNumber(p.output_price) ?? 0;
      if (!Number.isFinite(inP) || !Number.isFinite(caP) || !Number.isFinite(outP) || inP < 0 || caP < 0 || outP < 0) {
        formError.value = `峰价时段的价格必须为大于等于 0 的有效数值`;
        submitting.value = false;
        return;
      }
      validPeriods.push({
        name: '',
        start_time: p.start_time.trim() || '08:00',
        end_time: p.end_time.trim() || '24:00',
        input_price: inP,
        cached_price: caP,
        output_price: outP,
        include_weekends: Boolean(p.include_weekends),
      });
    }

    const trimmedExpiresAt = form.value.expires_at.trim();
    const trimmedLifecycleNote = form.value.lifecycle_note.trim();
    const expiresChanged = !editingModelName.value || trimmedExpiresAt !== originalExpiresAt.value;
    const noteChanged = !editingModelName.value || trimmedLifecycleNote !== originalLifecycleNote.value;

    if (trimmedLifecycleNote.length > 512) {
      formError.value = '生命周期备注不能超过 512 个字符';
      submitting.value = false;
      return;
    }

    const rfc3339Re = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})$/i;
    let expiresField: { expires_at: string } | Record<string, never> = {};
    if (trimmedExpiresAt && expiresChanged) {
      const parsedMs = Date.parse(trimmedExpiresAt);
      if (!rfc3339Re.test(trimmedExpiresAt) || !Number.isFinite(parsedMs)) {
        formError.value = '过期时间格式无效，请使用 RFC 3339 格式（如 2027-01-31T00:00:00Z）';
        submitting.value = false;
        return;
      }
      if (parsedMs <= Date.now()) {
        formError.value = '过期时间必须晚于当前时间';
        submitting.value = false;
        return;
      }
      expiresField = { expires_at: trimmedExpiresAt };
    } else if (editingModelName.value && !trimmedExpiresAt && originalExpiresAt.value) {
      // 显式清除已有过期时间 -> 传空字符串由后端置回永久
      expiresField = { expires_at: '' };
    }

    let lifecycleNoteField: { lifecycle_note: string } | Record<string, never> = {};
    if (trimmedLifecycleNote && noteChanged) {
      lifecycleNoteField = { lifecycle_note: trimmedLifecycleNote };
    } else if (editingModelName.value && !trimmedLifecycleNote && originalLifecycleNote.value) {
      lifecycleNoteField = { lifecycle_note: '' };
    }

    const payloadData = {
      provider: props.providerName,
      tier: form.value.tier,
      context_window: form.value.context_window,
      max_output: form.value.max_output.trim() || '128k',
      thinking_default: form.value.thinking_default,
      thinking_max: form.value.thinking_default === 'Off' ? 'Off' : 'High',
      thinking_efforts: form.value.thinking_efforts,
      input_types: form.value.input_types,
      output_types: form.value.output_types,
      protocol: form.value.protocol ? form.value.protocol.trim() : '',
      base_url: form.value.base_url ? form.value.base_url.trim() : '',
      proxy: form.value.proxy.trim(),
      display_name: form.value.display_name ? form.value.display_name.trim() : '',
      pricing_mode: (validPeriods.length > 0 ? 'peak_valley' : 'uniform') as PricingMode,
      pricing_periods: validPeriods,
      ...(temperature !== undefined ? { temperature } : {}),
      ...(topP !== undefined ? { top_p: topP } : {}),
      ...(inputPrice !== undefined ? { input_price: inputPrice } : {}),
      ...(cachedPrice !== undefined ? { cached_price: cachedPrice } : {}),
      ...(outputPrice !== undefined ? { output_price: outputPrice } : {}),
      ...(priority !== undefined ? { priority } : {}),
      // 显式清除 → rate_limits=null（后端置回 None）；未配置 → 缺省不改动既有值。
      ...(rateLimitsCleared.value ? { rate_limits: null } : rateLimits !== undefined ? { rate_limits: rateLimits } : {}),
      ...expiresField,
      ...lifecycleNoteField,
    };

    // 提交链路必须可等待：注入的 prop 回调优先，其次是 vnode 上的事件监听器
    // （现有调用方 ProviderCard 仍只绑定 @update/@create，无需改动即生效），
    // 最后才是 emit 降级（父层未绑定任何处理器时保持原行为）。
    if (editingModelName.value) {
      const updateHandler = props.onUpdateModel ?? (eventHandler('onUpdate') as UpdateModelHandler | undefined);
      if (updateHandler) {
        await updateHandler(editingModelName.value, payloadData);
      } else {
        emit('update', editingModelName.value, payloadData);
      }
    } else {
      const createHandler = props.onCreateModel ?? (eventHandler('onCreate') as CreateModelHandler | undefined);
      if (createHandler) {
        await createHandler({
          name,
          ...payloadData,
        });
      } else {
        emit('create', {
          name,
          ...payloadData,
        });
      }
    }
    // 仅在提交真正成功后收起表单：失败由下面的 catch 写入 formError，表单内容保留。
    cancelForm();
  } catch (err: unknown) {
    formError.value = err instanceof Error ? err.message : String(err);
  } finally {
    submitting.value = false;
  }
}

/** 正在拨测可用性的模型名集合（reactive Set：并发拨测互不阻塞，各自转 spinner）。 */
const testingModels = reactive(new Set<string>());

/**
 * 模型可用性拨测：走管理面 `/api/admin/models/{name}/test`（带 provider 消歧），
 * 服务端真实 1-token 推理并回传 latency_ms；`res.success` 决定成功/失败 toast。
 * 401 单飞路径由 alova 统一处理（正确触发登出），此处不重复弹错；
 * 管理写被关闭（404 信封 → AdminWriteDisabledError）给出「管理写未开启」语义。
 */
async function handleTestModel(m: ModelView) {
  if (testingModels.has(m.name)) return;
  const label = m.display_name || m.name;
  testingModels.add(m.name);
  try {
    const res = await adminApi.testModel(m.name, props.providerName).send();
    localLivenessOverrides[m.name] = deriveLivenessFromTestResult(res, effectiveLiveness(m));
    emit('tested', m.name);
    if (res.success) {
      toast.success(`模型 "${label}" 可用 (${res.latency_ms} ms)`);
    } else {
      toast.error(`模型 "${label}" 不可用: ${res.message}`);
    }
  } catch (err: unknown) {
    if (isUnauthorized(err)) return;
    const message = isAdminWriteDisabled(err)
      ? '管理写未开启'
      : err instanceof Error
        ? err.message
        : String(err);
    toast.error(`模型 "${label}" 不可用: ${message}`);
  } finally {
    testingModels.delete(m.name);
  }
}

async function handleDelete(name: string) {
  if (!props.adminWriteEnabled) return;
  const confirmed = await toast.confirm({
    title: '删除模型',
    message: `确定删除模型 "${name}" 吗？该操作不会中断当前在途请求。`,
    confirmText: '确认删除',
    cancelText: '取消',
    variant: 'destructive',
  });
  if (!confirmed) {
    return;
  }
  try {
    if (props.onDeleteModel) {
      await props.onDeleteModel(name, props.providerName);
    } else {
      emit('delete', name);
    }
    delete localLivenessOverrides[name];
    toast.success(`模型 "${name}" 已成功删除`);
  } catch (err: unknown) {
    toast.error(`删除失败: ${err instanceof Error ? err.message : String(err)}`);
  }
}

</script>

<template>
  <div class="space-y-2">
    <!-- 标题与快捷添加按钮 (支持独立折叠) -->
    <div
      class="flex items-center justify-between min-h-[32px] pb-1 cursor-pointer select-none"
      @click="isExpanded = !isExpanded"
    >
      <div class="flex items-center gap-2 text-sm font-semibold text-slate-800 leading-6">
        <Icons name="sparkles" size="15" class="text-amber-600" />
        模型 ({{ models.length }})
        <UiBadge
          v-if="inactiveCount > 0"
          variant="destructive"
          dot
          data-testid="models-header-inactive-count"
        >
          失活 {{ inactiveCount }}
        </UiBadge>
        <UiTooltip content="该服务商对外暴露的可路由模型字典及其上下文与思考强度参数">
          <Icons name="info" size="13" class="text-slate-400 cursor-pointer" />
        </UiTooltip>
      </div>

      <div class="flex items-center gap-1.5" @click.stop>
        <UiButton
          variant="ghost"
          size="sm"
          :disabled="!adminWriteEnabled || isAdding || pickerLoading"
          data-testid="add-model-btn"
          class="text-slate-800 hover:text-slate-950 hover:bg-slate-100/70 font-medium px-2.5 py-1 text-[13px]"
          @click="handleAddClick"
        >
          <Icons name="plus" size="14" />
          {{ pickerLoading ? '获取中…' : '模型' }}
        </UiButton>
        <UiButton
          variant="ghost"
          size="icon"
          :aria-label="isExpanded ? '收起模型列表' : '展开模型列表'"
          class="text-slate-400 hover:text-slate-600"
          data-testid="toggle-models-btn"
          @click="isExpanded = !isExpanded"
        >
          <Icons :name="isExpanded ? 'chevron-down' : 'chevron-right'" size="15" />
        </UiButton>
      </div>
    </div>

    <!-- 可独立折叠的内容容器 (默认折叠) -->
    <UiCollapsible :open="isExpanded">
      <div class="pt-2 space-y-2">
        <!-- 行内平滑展开新建模型表单 -->
        <UiCollapsible :open="isAdding">
          <div class="p-5 bg-white/70 backdrop-blur-md border border-white/60 shadow-xs rounded-xl mb-3 text-xs space-y-4">
            <div class="flex items-center justify-between pb-2 border-b border-slate-200/50">
              <span class="font-semibold text-slate-800 text-sm">新建模型配置</span>
              <button
                type="button"
                class="text-slate-400 hover:text-slate-600 cursor-pointer"
                @click="cancelForm"
              >
                <Icons name="cross" size="14" />
              </button>
            </div>

            <div v-if="formError" class="p-2.5 bg-rose-50 text-rose-600 rounded-lg text-xs font-medium">
              {{ formError }}
            </div>

            <form class="space-y-6" @submit.prevent="handleSubmit">
              <!-- 模型 ID 输入 (同一行2列) -->
              <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-center">
                <label class="sm:col-span-3 text-slate-700 font-medium text-xs">模型 ID *</label>
                <div class="sm:col-span-9">
                  <input
                    v-model="form.name"
                    type="text"
                    placeholder="例如: gpt-4o，必须与上游模型标识一致"
                    required
                    autocomplete="off"
                    class="w-full bg-white border border-slate-200/80 rounded-lg px-3 py-1.5 text-xs text-slate-800 focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                    data-testid="model-name-input"
                  />
                </div>
              </div>

              <!-- 模型显示名称 (选填，同一行2列) -->
              <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-center">
                <label class="sm:col-span-3 text-slate-700 font-medium text-xs">显示名称 (选填)</label>
                <div class="sm:col-span-9">
                  <input
                    v-model="form.display_name"
                    type="text"
                    placeholder="控制台展示用，留空则显示模型 ID"
                    autocomplete="off"
                    class="w-full bg-white border border-slate-200/80 rounded-lg px-3 py-1.5 text-xs text-slate-800 focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                    data-testid="model-display-name-input"
                  />
                </div>
              </div>

              <!-- 模型分级 (Tier) 按钮选项组 (同一行2列) -->
              <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-center">
                <label class="sm:col-span-3 text-slate-700 font-medium text-xs">模型分级 (Tier)</label>
                <div class="sm:col-span-9">
                  <div
                    class="grid grid-cols-3 gap-1.5 p-1 bg-slate-100/90 rounded-lg select-none border border-slate-200/70"
                    data-testid="model-tier-buttons"
                  >
                    <button
                      v-for="t in MODEL_TIERS"
                      :key="t.value"
                      type="button"
                      :data-testid="`tier-btn-${t.value.toLowerCase()}`"
                      class="py-1 px-2 rounded-md text-xs font-medium transition-[color,background-color,border-color,box-shadow,transform,opacity] cursor-pointer text-center"
                      :class="[
                        form.tier === t.value
                          ? 'bg-slate-900 text-white shadow-2xs font-semibold'
                          : 'text-slate-600 hover:text-slate-900 hover:bg-white/50'
                      ]"
                      @click="form.tier = t.value"
                    >
                      {{ t.label }}
                    </button>
                  </div>
                </div>
              </div>

              <!-- 上下文窗口 (Context Window) 按钮选项组 (同一行2列) -->
              <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-center">
                <label class="sm:col-span-3 text-slate-700 font-medium text-xs">上下文窗口</label>
                <div class="sm:col-span-9">
                  <div
                    class="flex flex-wrap items-center gap-1.5 p-1 bg-slate-100/90 rounded-lg select-none border border-slate-200/70"
                    data-testid="context-window-buttons"
                  >
                    <button
                      v-for="p in CONTEXT_PRESETS"
                      :key="p"
                      type="button"
                      :data-testid="`context-btn-${p}`"
                      class="flex-1 py-1 px-2 rounded-md text-xs font-medium transition-[color,background-color,border-color,box-shadow,transform,opacity] cursor-pointer text-center"
                      :class="[
                        !isCustomContext && form.context_window?.toLowerCase() === p.toLowerCase()
                          ? 'bg-slate-900 text-white shadow-2xs font-semibold'
                          : 'text-slate-600 hover:text-slate-900 hover:bg-white/50'
                      ]"
                      @click="setContextPreset(p)"
                    >
                      {{ p.toUpperCase() }}
                    </button>
                    <button
                      type="button"
                      data-testid="context-btn-custom"
                      class="py-1 px-3 rounded-md text-xs font-medium transition-[color,background-color,border-color,box-shadow,transform,opacity] cursor-pointer text-center"
                      :class="[
                        isCustomContext
                          ? 'bg-slate-900 text-white shadow-2xs font-semibold'
                          : 'text-slate-600 hover:text-slate-900 hover:bg-white/50'
                      ]"
                      @click="selectCustomContext"
                    >
                      自定义
                    </button>
                  </div>

                  <UiCollapsible :open="isCustomContext">
                    <input
                      v-model="form.context_window"
                      type="text"
                      placeholder="输入自定义上下文容量，例如: 256k"
                      class="w-full bg-white border border-slate-200/80 rounded-lg px-3 py-1.5 text-xs text-slate-800 focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500 mt-1"
                      data-testid="model-context-window-input"
                    />
                  </UiCollapsible>
                </div>
              </div>

              <!-- 最大输出上限 (Max Output) -->
              <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-center">
                <label class="sm:col-span-3 text-slate-700 font-medium text-xs flex items-center gap-1">
                  <span>最大输出上限</span>
                  <UiTooltip content="模型单次输出 token 上限；思考 token 与正文/JSON 输出共用此预算">
                    <Icons name="info" size="12" class="text-slate-400 cursor-pointer" />
                  </UiTooltip>
                </label>
                <div class="sm:col-span-9">
                  <input
                    v-model="form.max_output"
                    type="text"
                    placeholder="例如: 128k"
                    class="w-full bg-white border border-slate-200/80 rounded-lg px-3 py-1.5 text-xs text-slate-800 focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                    data-testid="model-max-output-input"
                  />
                  <div class="mt-1 text-[11px] text-slate-400">默认 128K，可按模型上限调整（思考与正文/JSON 共用输出预算）</div>
                </div>
              </div>

              <!-- 思考强度 (支持 Off, Low, Medium, High, Max 映射) -->
              <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-center">
                <label class="sm:col-span-3 text-slate-700 font-medium text-xs flex items-center gap-1">
                  <span>思考强度映射</span>
                  <UiTooltip content="设置模型思考强度映射（支持 Off/Low/Medium/High/Max，支持将模型的 xhigh/ultra 映射为 Max/High 级别）">
                    <Icons name="info" size="12" class="text-slate-400 cursor-pointer" />
                  </UiTooltip>
                </label>
                <div class="sm:col-span-9">
                  <ThinkingEffortSelect
                    v-model:default-effort="form.thinking_default"
                  />
                  <div class="mt-2 pt-2 border-t border-slate-200/60">
                    <ThinkingEffortMapEditor
                      v-model="form.thinking_efforts"
                    />
                  </div>
                  <div class="mt-1 text-[11px] text-slate-400">
                    提示：未配置时默认映射为 High；超深度模型（如 xhigh/ultra）可映射为 Max/High。
                  </div>
                </div>
              </div>

              <!-- 输入模态与输出模态 (按两列分别排列) -->
              <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-center" data-testid="model-modalities-section">
                <label class="sm:col-span-3 text-slate-700 font-medium text-xs">模态支持</label>
                <div class="sm:col-span-9 grid grid-cols-1 sm:grid-cols-2 gap-3">
                  <!-- 输入模态列 -->
                  <div class="flex items-center justify-between p-2.5 bg-slate-100/70 rounded-lg border border-slate-200/60" data-testid="model-input-modalities">
                    <span class="text-xs text-slate-700 font-medium select-none">输入:</span>
                    <div class="flex items-center gap-1.5">
                      <UiTooltip
                        v-for="m in MODALITIES"
                        :key="`in-${m.id}`"
                        :content="`输入支持: ${m.label} (点击切换)`"
                      >
                        <button
                          type="button"
                          :data-testid="`input-modality-btn-${m.id}`"
                          class="h-7 w-7 rounded-md flex items-center justify-center transition-[color,background-color,border-color,box-shadow,transform,opacity] cursor-pointer"
                          :class="[
                            form.input_types.includes(m.id)
                              ? 'bg-slate-900 text-white shadow-2xs font-semibold'
                              : 'bg-white text-slate-400 hover:text-slate-700 hover:bg-slate-50 border border-slate-200/60'
                          ]"
                          @click="toggleInputModality(m.id)"
                        >
                          <Icons :name="m.icon" size="14" />
                        </button>
                      </UiTooltip>
                    </div>
                  </div>

                  <!-- 输出模态列 -->
                  <div class="flex items-center justify-between p-2.5 bg-slate-100/70 rounded-lg border border-slate-200/60" data-testid="model-output-modalities">
                    <span class="text-xs text-slate-700 font-medium select-none">输出:</span>
                    <div class="flex items-center gap-1.5">
                      <UiTooltip
                        v-for="m in MODALITIES"
                        :key="`out-${m.id}`"
                        :content="`输出支持: ${m.label} (点击切换)`"
                      >
                        <button
                          type="button"
                          :data-testid="`output-modality-btn-${m.id}`"
                          class="h-7 w-7 rounded-md flex items-center justify-center transition-[color,background-color,border-color,box-shadow,transform,opacity] cursor-pointer"
                          :class="[
                            form.output_types.includes(m.id)
                              ? 'bg-slate-900 text-white shadow-2xs font-semibold'
                              : 'bg-white text-slate-400 hover:text-slate-700 hover:bg-slate-50 border border-slate-200/60'
                          ]"
                          @click="toggleOutputModality(m.id)"
                        >
                          <Icons :name="m.icon" size="14" />
                        </button>
                      </UiTooltip>
                    </div>
                  </div>
                </div>
              </div>

              <!-- 下级折叠层级：标题直接是“高级” -->
              <div class="pt-1">
                <button
                  type="button"
                  class="text-xs font-semibold text-slate-600 hover:text-slate-900 inline-flex items-center gap-1 cursor-pointer py-1 select-none"
                  data-testid="toggle-advanced-btn"
                  @click="showAdvanced = !showAdvanced"
                >
                  <Icons :name="showAdvanced ? 'chevron-down' : 'chevron-right'" size="12" />
                  高级
                </button>

                <UiCollapsible :open="showAdvanced">
                  <div class="p-3.5 bg-slate-100/70 backdrop-blur-xs rounded-lg space-y-3.5 mt-1.5 border border-slate-200/60">
                    <!-- 3 种底层协议选项 (同一行2列) -->
                    <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-center">
                      <label class="sm:col-span-3 text-slate-600 font-medium text-xs">协议覆盖</label>
                      <div class="sm:col-span-9">
                        <div class="flex flex-wrap gap-1.5" data-testid="model-protocol-options">
                          <button
                            v-for="opt in PROTOCOL_OPTIONS"
                            :key="opt.value"
                            type="button"
                            :data-testid="`model-proto-${opt.value}`"
                            class="px-2.5 py-1 rounded-md text-xs font-medium transition-[color,background-color,border-color,box-shadow,transform,opacity] cursor-pointer border"
                            :class="[
                              form.protocol === opt.value
                                ? 'bg-slate-900 text-white border-slate-900 shadow-2xs font-semibold'
                                : 'bg-white text-slate-600 border-slate-200 hover:border-slate-300'
                            ]"
                            @click="selectProtocol(opt.value)"
                          >
                            {{ opt.label }}
                          </button>
                        </div>
                        <p class="text-3xs text-slate-400 mt-1">未选中时继承服务商默认协议；点击已选协议可取消选择。</p>
                      </div>
                    </div>

                    <!-- 专属 base_url 输入框 (同一行2列) -->
                    <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-center">
                      <label class="sm:col-span-3 text-slate-600 font-medium text-xs">Base URL</label>
                      <div class="sm:col-span-9">
                        <input
                          v-model="form.base_url"
                          type="text"
                          placeholder="例如: https://api.openai.com/v1 或留空继承服务商配置"
                          class="w-full bg-white border border-slate-200/80 rounded-lg px-2.5 py-1.5 text-xs text-slate-800 focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                          data-testid="model-base-url-input"
                        />
                      </div>
                    </div>

                    <!-- 走代理开关 (同一行2列)：开=该模型经代理拨上游，关=直连/继承服务商 -->
                    <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-center">
                      <label class="sm:col-span-3 text-slate-600 font-medium text-xs">
                        <span class="flex items-center gap-1">
                          <span>走代理</span>
                          <UiTooltip content="开启后该模型经下方代理地址拨上游（默认本机 pproxy http://127.0.0.1:8899）；关闭则直连。留空继承服务商配置。">
                            <Icons name="info" size="12" class="text-slate-400 cursor-pointer" />
                          </UiTooltip>
                        </span>
                      </label>
                      <div class="sm:col-span-9">
                        <label class="inline-flex items-center gap-1.5 text-xs text-slate-600 select-none cursor-pointer">
                          <input
                            v-model="proxyEnabled"
                            type="checkbox"
                            class="rounded border-slate-300 text-slate-900 focus:ring-0 cursor-pointer"
                            data-testid="model-proxy-enabled"
                          />
                          <span>{{ proxyEnabled ? '经代理拨上游' : '直连' }}</span>
                        </label>
                        <input
                          v-if="proxyEnabled"
                          v-model="form.proxy"
                          type="text"
                          placeholder="例如: http://127.0.0.1:8899"
                          class="mt-1.5 w-full bg-white border border-slate-200/80 rounded-lg px-2.5 py-1.5 text-xs text-slate-800 focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                          data-testid="model-proxy-input"
                        />
                        <p v-else class="text-3xs text-slate-400 mt-1">关闭 = 直连；需要该模型经代理（如 pproxy 出海）访问上游时打开此开关。</p>
                      </div>
                    </div>

                    <!-- 默认采样参数 (请求未传时生效，同一行2列) -->
                    <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-center">
                      <label class="sm:col-span-3 text-slate-600 font-medium text-xs">默认采样</label>
                      <div class="sm:col-span-9 grid grid-cols-2 gap-2">
                        <div>
                          <input
                            v-model="form.temperature"
                            type="text"
                            inputmode="decimal"
                            placeholder="Temperature 如 0.7"
                            class="w-full bg-white border border-slate-200/80 rounded-lg px-2.5 py-1.5 text-xs text-slate-800 focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                            data-testid="model-temperature-input"
                          />
                        </div>
                        <div>
                          <input
                            v-model="form.top_p"
                            type="text"
                            inputmode="decimal"
                            placeholder="Top P 如 0.9"
                            class="w-full bg-white border border-slate-200/80 rounded-lg px-2.5 py-1.5 text-xs text-slate-800 focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                            data-testid="model-top-p-input"
                          />
                        </div>
                      </div>
                    </div>
                    <!-- 路由优先级 (数值越大越优先；与其他服务商同名模型比较) -->
                    <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-center">
                      <label class="sm:col-span-3 text-slate-600 font-medium text-xs">
                        <span class="flex items-center gap-1">
                          <span>路由优先级</span>
                          <UiTooltip content="数值越大，同名模型跨服务商时越优先被尝试（优先于价格/延迟等策略评分）。留空为 0。">
                            <Icons name="info" size="12" class="text-slate-400 cursor-pointer" />
                          </UiTooltip>
                        </span>
                      </label>
                      <div class="sm:col-span-9">
                        <input
                          v-model="form.priority"
                          type="text"
                          inputmode="numeric"
                          placeholder="例如 10（留空 = 0，无偏好）"
                          class="w-full bg-white border border-slate-200/80 rounded-lg px-2.5 py-1.5 text-xs text-slate-800 focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                          data-testid="model-priority-input"
                        />
                      </div>
                    </div>

                    <!-- 频率限额 (RPM/TPM/窗口秒数/并发，同一行2列) -->
                    <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-start pt-1">
                      <div class="sm:col-span-3 text-slate-600 font-medium text-xs pt-1.5">
                        <span class="flex items-center gap-1">
                          <span>频率限额</span>
                          <UiTooltip content="每 key 短窗限额（RPM/TPM/窗口秒数/并发）。留空 = 未配置（继承服务商默认）。cached token 是否计入 TPM 可按上游口径勾选。">
                            <Icons name="info" size="12" class="text-slate-400 cursor-pointer" />
                          </UiTooltip>
                        </span>
                        <p class="text-3xs text-slate-400 font-normal mt-0.5">RPM/TPM/窗口/并发</p>
                      </div>
                      <div class="sm:col-span-9 grid grid-cols-2 gap-2.5" data-testid="model-rate-limits">
                        <div>
                          <label class="block text-slate-500 mb-0.5 text-3xs">RPM（每分钟请求数）</label>
                          <input
                            v-model="form.rate_limits.rpm"
                            type="text"
                            inputmode="numeric"
                            placeholder="如 10"
                            class="w-full bg-white border border-slate-200/80 rounded px-2.5 py-1 text-xs text-slate-800 font-mono focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                            data-testid="model-rpm-input"
                          />
                        </div>
                        <div>
                          <label class="block text-slate-500 mb-0.5 text-3xs">TPM（每分钟 token 数）</label>
                          <input
                            v-model="form.rate_limits.tpm"
                            type="text"
                            inputmode="numeric"
                            placeholder="如 100000"
                            class="w-full bg-white border border-slate-200/80 rounded px-2.5 py-1 text-xs text-slate-800 font-mono focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                            data-testid="model-tpm-input"
                          />
                        </div>
                        <div>
                          <label class="block text-slate-500 mb-0.5 text-3xs">窗口秒数</label>
                          <input
                            v-model="form.rate_limits.window_secs"
                            type="text"
                            inputmode="numeric"
                            placeholder="默认 60"
                            class="w-full bg-white border border-slate-200/80 rounded px-2.5 py-1 text-xs text-slate-800 font-mono focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                            data-testid="model-window-secs-input"
                          />
                        </div>
                        <div>
                          <label class="block text-slate-500 mb-0.5 text-3xs">并发上限</label>
                          <input
                            v-model="form.rate_limits.concurrency"
                            type="text"
                            inputmode="numeric"
                            placeholder="如 4"
                            class="w-full bg-white border border-slate-200/80 rounded px-2.5 py-1 text-xs text-slate-800 font-mono focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                            data-testid="model-concurrency-input"
                          />
                        </div>
                        <label class="col-span-2 inline-flex items-center gap-1.5 text-xs text-slate-600 select-none cursor-pointer pt-0.5">
                          <input
                            v-model="form.rate_limits.count_cached"
                            type="checkbox"
                            class="rounded border-slate-300 text-slate-900 focus:ring-0 cursor-pointer"
                            data-testid="model-count-cached-input"
                          />
                          <span>缓存 token 计入 TPM</span>
                        </label>
                        <div class="col-span-2 flex items-center gap-2 pt-0.5">
                          <button
                            type="button"
                            class="text-3xs text-slate-400 hover:text-rose-600 underline underline-offset-2 cursor-pointer transition-colors"
                            data-testid="model-rate-limits-clear"
                            @click.prevent="clearRateLimits()"
                          >
                            清除限额（置回未配置）
                          </button>
                        </div>
                      </div>
                    </div>

                    <!-- 生命周期 / 有效期 (可选，用于限时免费模型自动下线) -->
                    <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-start pt-1">
                      <div class="sm:col-span-3 text-slate-600 font-medium text-xs pt-1.5">
                        <span class="flex items-center gap-1">
                          <span>有效期</span>
                          <UiTooltip content="可选 RFC 3339 UTC 过期时间（如 2027-01-31T00:00:00Z）。到期后自动从路由与 /v1/models 下线，留空表示永久有效。">
                            <Icons name="info" size="12" class="text-slate-400 cursor-pointer" />
                          </UiTooltip>
                        </span>
                      </div>
                      <div class="sm:col-span-9 space-y-2">
                        <div class="flex flex-wrap items-center gap-1.5">
                          <button
                            v-for="preset in TTL_PRESETS"
                            :key="preset.testid"
                            type="button"
                            :data-testid="preset.testid"
                            class="px-2 py-0.5 rounded-md text-xs font-medium border transition-colors cursor-pointer"
                            :class="[
                              preset.days === 0 && !form.expires_at.trim()
                                ? 'bg-slate-900 text-white border-slate-900'
                                : 'bg-white text-slate-600 border-slate-200 hover:border-slate-300'
                            ]"
                            @click="applyTtlPreset(preset.days)"
                          >
                            {{ preset.label }}
                          </button>
                        </div>
                        <input
                          v-model="form.expires_at"
                          type="text"
                          placeholder="留空 = 永久有效；或填 RFC 3339 UTC 如 2027-01-31T00:00:00Z"
                          class="w-full bg-white border border-slate-200/80 rounded-lg px-2.5 py-1.5 text-xs text-slate-800 font-mono focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                          data-testid="model-expires-at-input"
                        />
                        <input
                          v-model="form.lifecycle_note"
                          type="text"
                          maxlength="512"
                          placeholder="生命周期备注（选填，如：限免活动截止 1 月底）"
                          class="w-full bg-white border border-slate-200/80 rounded-lg px-2.5 py-1.5 text-xs text-slate-800 focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                          data-testid="model-lifecycle-note-input"
                        />
                      </div>
                    </div>

                    <!-- 价格与峰谷模式 (同一行2列：默认价格为谷价，可添加峰价时段) -->
                    <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-start pt-1">
                      <div class="sm:col-span-3 text-slate-600 font-medium text-xs pt-1.5">
                        <span>价格</span>
                        <p class="text-3xs text-slate-400 font-normal mt-0.5">￥/M tokens</p>
                      </div>
                      <div class="sm:col-span-9 space-y-3">
                        <!-- 默认价格 (谷价) 基础价格卡片 -->
                        <div class="p-3 bg-slate-100/60 rounded-lg border border-slate-200/60">
                          <div class="flex items-center justify-between mb-2">
                            <span class="text-xs font-semibold text-slate-800 flex items-center gap-1">
                              <span>默认价格（谷价）</span>
                              <UiTooltip content="未进入峰价特别时段或非峰价周末时，统一按此单价计费">
                                <Icons name="info" size="12" class="text-slate-400 cursor-pointer" />
                              </UiTooltip>
                            </span>
                            <span class="text-3xs text-slate-400 font-mono">常规/非高峰</span>
                          </div>
                          <div class="grid grid-cols-3 gap-2.5">
                            <div>
                              <label class="block text-slate-500 mb-0.5 text-3xs">输入单价</label>
                              <input
                                v-model="form.input_price"
                                type="text"
                                inputmode="decimal"
                                placeholder="0.00"
                                class="w-full bg-white border border-slate-200/80 rounded px-2.5 py-1 text-xs text-slate-800 font-mono focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                                data-testid="model-input-price-input"
                              />
                            </div>
                            <div>
                              <label class="block text-slate-500 mb-0.5 text-3xs">缓存单价</label>
                              <input
                                v-model="form.cached_price"
                                type="text"
                                inputmode="decimal"
                                placeholder="0.00"
                                class="w-full bg-white border border-slate-200/80 rounded px-2.5 py-1 text-xs text-slate-800 font-mono focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                                data-testid="model-cached-price-input"
                              />
                            </div>
                            <div>
                              <label class="block text-slate-500 mb-0.5 text-3xs">输出单价</label>
                              <input
                                v-model="form.output_price"
                                type="text"
                                inputmode="decimal"
                                placeholder="0.00"
                                class="w-full bg-white border border-slate-200/80 rounded px-2.5 py-1 text-xs text-slate-800 font-mono focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                                data-testid="model-output-price-input"
                              />
                            </div>
                          </div>
                        </div>

                        <!-- 峰价特别时段列表与添加按钮 (无空白行，用户点击添加时增加) -->
                        <div class="space-y-2.5">
                          <div v-if="form.pricing_periods.length > 0" class="flex items-center justify-between text-xs text-slate-700 font-medium">
                            <span class="flex items-center gap-1">
                              <span class="w-1.5 h-1.5 rounded-full bg-amber-500"></span>
                              峰价特别时段
                            </span>
                            <span class="text-3xs text-slate-400">仅在指定时段执行以下单价</span>
                          </div>

                          <div
                            v-for="(period, pIdx) in form.pricing_periods"
                            :key="`period-${pIdx}`"
                            class="p-2.5 bg-white/80 rounded-lg border border-slate-200/70 text-xs space-y-2"
                          >
                            <div class="flex flex-wrap items-center gap-2.5 justify-between">
                              <!-- 0-23整点时段选择器与包含周末勾选 -->
                              <div class="flex items-center gap-2 shrink-0">
                                <span class="text-xs text-amber-700 font-medium bg-amber-50 px-1.5 py-0.5 rounded border border-amber-200/60">峰时</span>
                                <HourRangePicker
                                  v-model:start-time="period.start_time"
                                  v-model:end-time="period.end_time"
                                />
                                <label class="inline-flex items-center gap-1 text-xs text-slate-600 select-none cursor-pointer">
                                  <input
                                    v-model="period.include_weekends"
                                    type="checkbox"
                                    class="rounded border-slate-300 text-slate-900 focus:ring-0 cursor-pointer"
                                  />
                                  <span>包含周末</span>
                                </label>
                              </div>

                              <!-- 紧凑单价输入框 (输入、缓存、输出单价并排一行) -->
                              <div class="flex items-center gap-2.5 grow sm:grow-0 justify-end">
                                <div class="flex items-center gap-1">
                                  <span class="text-3xs text-slate-500 shrink-0 font-medium">输入:</span>
                                  <input
                                    v-model="period.input_price"
                                    type="text"
                                    inputmode="decimal"
                                    placeholder="0.00"
                                    class="w-16 bg-white border border-slate-200 rounded px-1.5 py-1 text-xs text-slate-800 font-mono text-right"
                                  />
                                </div>
                                <div class="flex items-center gap-1">
                                  <span class="text-3xs text-slate-500 shrink-0 font-medium">缓存:</span>
                                  <input
                                    v-model="period.cached_price"
                                    type="text"
                                    inputmode="decimal"
                                    placeholder="0.00"
                                    class="w-16 bg-white border border-slate-200 rounded px-1.5 py-1 text-xs text-slate-800 font-mono text-right"
                                  />
                                </div>
                                <div class="flex items-center gap-1">
                                  <span class="text-3xs text-slate-500 shrink-0 font-medium">输出:</span>
                                  <input
                                    v-model="period.output_price"
                                    type="text"
                                    inputmode="decimal"
                                    placeholder="0.00"
                                    class="w-16 bg-white border border-slate-200 rounded px-1.5 py-1 text-xs text-slate-800 font-mono text-right"
                                  />
                                </div>

                                <button
                                  type="button"
                                  class="text-slate-400 hover:text-rose-600 p-1 cursor-pointer ml-0.5 shrink-0"
                                  title="删除峰价时段"
                                  @click="removePricingPeriod(pIdx)"
                                >
                                  <Icons name="trash" size="13" />
                                </button>
                              </div>
                            </div>
                          </div>

                          <button
                            type="button"
                            class="w-full py-1.5 border border-dashed border-slate-300 hover:border-slate-400 rounded-lg text-xs text-slate-600 hover:text-slate-900 flex items-center justify-center gap-1 cursor-pointer bg-slate-50/50"
                            @click="addPricingPeriod"
                          >
                            <Icons name="plus" size="13" />
                            添加峰价特别时段
                          </button>
                        </div>
                      </div>
                    </div>
                  </div>
                </UiCollapsible>
              </div>

              <div class="flex items-center justify-end gap-2 pt-2 border-t border-slate-200/60">
                <UiButton variant="ghost" size="sm" @click="cancelForm">
                  取消
                </UiButton>
                <UiButton
                  type="submit"
                  size="sm"
                  :disabled="submitting || !adminWriteEnabled"
                  data-testid="submit-model-btn"
                >
                  {{ submitting ? '保存中...' : '保存模型' }}
                </UiButton>
              </div>
            </form>
          </div>
        </UiCollapsible>

    <!-- 模型条目列表 (彻底去除第三层边框与背景，平滑轻盈) -->
    <div v-if="models.length === 0" class="py-3 text-center text-xs text-slate-400 bg-transparent border-none rounded-lg">
      暂未注册模型，点击上方「+ 模型」快速挂载
    </div>

    <div v-else class="space-y-1">
      <!-- 生命周期/失活快速筛选条（仅当存在失活或限时/过期模型时展示） -->
      <div
        v-if="inactiveCount > 0 || expiringOrExpiredCount > 0"
        class="flex flex-wrap items-center gap-1.5 px-2 pb-1.5 text-xs"
        data-testid="model-lifecycle-filters"
      >
        <button
          type="button"
          data-testid="filter-models-all"
          class="px-2 py-0.5 rounded-md border transition-colors cursor-pointer"
          :class="modelFilter === 'all' ? 'bg-slate-900 text-white border-slate-900' : 'bg-white/70 text-slate-600 border-slate-200 hover:border-slate-300'"
          @click="modelFilter = 'all'"
        >
          全部 ({{ models.length }})
        </button>
        <button
          v-if="inactiveCount > 0"
          type="button"
          data-testid="filter-models-inactive"
          class="px-2 py-0.5 rounded-md border transition-colors cursor-pointer"
          :class="modelFilter === 'inactive' ? 'bg-rose-600 text-white border-rose-600' : 'bg-rose-50 text-rose-700 border-rose-200 hover:border-rose-300'"
          @click="modelFilter = 'inactive'"
        >
          仅失活 ({{ inactiveCount }})
        </button>
        <button
          v-if="expiringOrExpiredCount > 0"
          type="button"
          data-testid="filter-models-expiring"
          class="px-2 py-0.5 rounded-md border transition-colors cursor-pointer"
          :class="modelFilter === 'expiring' ? 'bg-amber-600 text-white border-amber-600' : 'bg-amber-50 text-amber-800 border-amber-200 hover:border-amber-300'"
          @click="modelFilter = 'expiring'"
        >
          限时/已过期 ({{ expiringOrExpiredCount }})
        </button>
      </div>

      <div
        v-for="m in filteredModels"
        :key="m.name"
        class="bg-transparent hover:bg-white/35 rounded-lg border-none transition-colors text-xs"
        data-testid="model-row"
      >
        <!-- 一等常显行 -->
        <div class="flex items-center justify-between px-3.5 py-2.5">
          <div class="flex items-center gap-2.5 min-w-0">
            <span class="font-semibold text-slate-800 text-sm truncate" :title="m.display_name ? `${m.display_name} (${m.name})` : m.name">{{ m.display_name || m.name }}</span>
            <span v-if="m.display_name" class="text-slate-400 text-xs font-mono truncate" :title="m.name">{{ m.name }}</span>
            <!-- 模型分级徽标 (统一为灰色) -->
            <UiBadge variant="secondary">
              {{ formatTierLabel(m.tier) }}
            </UiBadge>

            <!-- 免费徽标 (统一为灰色，仅在模型价格为 0 或名称以 -free 结尾时展示) -->
            <UiBadge v-if="isModelFree(m)" variant="secondary" data-testid="model-row-free">
              免费
            </UiBadge>

            <!-- 存活状态徽标：失活(醒目红告警) / 降级(琥珀) / 健康(绿点)；unknown 不展示 -->
            <UiTooltip
              v-if="effectiveLiveness(m) && effectiveLiveness(m)!.status !== 'unknown'"
              :content="livenessTooltip(effectiveLiveness(m)!)"
            >
              <UiBadge
                v-if="effectiveLiveness(m)!.status === 'inactive'"
                variant="destructive"
                dot
                data-testid="model-row-liveness-inactive"
              >
                失活
              </UiBadge>
              <UiBadge
                v-else-if="effectiveLiveness(m)!.status === 'degraded'"
                variant="warning"
                dot
                data-testid="model-row-liveness-degraded"
              >
                降级
              </UiBadge>
              <UiBadge
                v-else-if="effectiveLiveness(m)!.status === 'healthy'"
                variant="success"
                dot
                data-testid="model-row-liveness-healthy"
              >
                健康
              </UiBadge>
            </UiTooltip>

            <!-- 过期 / 限时徽标 -->
            <UiTooltip
              v-if="modelExpiryLabel(m)"
              :content="modelExpiryTooltip(m)"
            >
              <UiBadge
                :variant="modelExpiryLabel(m)!.variant"
                :data-testid="modelExpiryLabel(m)!.testid"
              >
                {{ modelExpiryLabel(m)!.text }}
              </UiBadge>
            </UiTooltip>
          </div>

          <div class="flex items-center gap-1.5 shrink-0">
            <!-- 测试可用性纯图标按钮：管理面拨测（POST /api/admin/models/{name}/test）真实 1 token -->
            <UiTooltip :content="testingModels.has(m.name) ? '拨测中…' : '测试模型可用性'">
              <UiButton
                variant="ghost"
                size="icon"
                :aria-label="`测试模型 ${m.name} 可用性`"
                :disabled="testingModels.has(m.name) || !adminWriteEnabled"
                data-testid="test-model-btn"
                class="text-slate-500 hover:text-sky-600 hover:bg-sky-50"
                @click="handleTestModel(m)"
              >
                <Icons
                  :name="testingModels.has(m.name) ? 'refresh' : 'zap'"
                  size="14"
                  :class="testingModels.has(m.name) ? 'animate-spin' : ''"
                />
              </UiButton>
            </UiTooltip>

            <!-- 编辑纯图标按钮 -->
            <UiTooltip content="编辑模型参数">
              <UiButton
                variant="ghost"
                size="icon"
                :aria-label="`编辑模型 ${m.name}`"
                :disabled="!adminWriteEnabled"
                data-testid="edit-model-btn"
                class="text-slate-500 hover:text-slate-900 hover:bg-slate-100"
                @click="openEditInline(m)"
              >
                <Icons name="edit" size="14" />
              </UiButton>
            </UiTooltip>

            <!-- 删除纯图标按钮 -->
            <UiTooltip content="移除此模型">
              <UiButton
                variant="ghost"
                size="icon"
                :aria-label="`删除模型 ${m.name}`"
                :disabled="!adminWriteEnabled"
                data-testid="delete-model-btn"
                class="text-slate-400 hover:text-rose-600 hover:bg-rose-50"
                @click="handleDelete(m.name)"
              >
                <Icons name="trash" size="14" />
              </UiButton>
            </UiTooltip>
          </div>
        </div>

        <!-- 当前模型的平滑内联编辑区 -->
        <UiCollapsible :open="editingModelName === m.name">
          <div class="p-5 bg-white/70 backdrop-blur-md border border-white/60 shadow-xs rounded-xl text-xs space-y-4 my-2">
            <div class="flex items-center justify-between gap-3 min-w-0 pb-2 border-b border-slate-200/50">
              <span class="font-semibold text-slate-800 text-sm truncate" :title="m.name">编辑模型: {{ m.name }}</span>
              <button
                type="button"
                class="text-slate-400 hover:text-slate-600 cursor-pointer shrink-0 p-1"
                aria-label="关闭编辑"
                @click="cancelForm"
              >
                <Icons name="cross" size="14" />
              </button>
            </div>

            <div v-if="formError" class="p-2.5 bg-rose-50 text-rose-600 rounded-lg text-xs font-medium">
              {{ formError }}
            </div>

            <form class="space-y-6" @submit.prevent="handleSubmit">
              <!-- 显示名称 (选填，仅控制台展示，同一行2列) -->
              <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-center">
                <label class="sm:col-span-3 text-slate-700 font-medium text-xs">显示名称 (选填)</label>
                <div class="sm:col-span-9">
                  <input
                    v-model="form.display_name"
                    type="text"
                    placeholder="留空则显示模型 ID"
                    autocomplete="off"
                    class="w-full bg-white border border-slate-200/80 rounded-lg px-3 py-1.5 text-xs text-slate-800 focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                    data-testid="model-display-name-input"
                  />
                </div>
              </div>

              <!-- 模型分级 (Tier) 按钮选项组 (同一行2列) -->
              <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-center">
                <label class="sm:col-span-3 text-slate-700 font-medium text-xs">模型分级 (Tier)</label>
                <div class="sm:col-span-9">
                  <div
                    class="grid grid-cols-3 gap-1.5 p-1 bg-slate-100/90 rounded-lg select-none border border-slate-200/70"
                    data-testid="model-tier-buttons"
                  >
                    <button
                      v-for="t in MODEL_TIERS"
                      :key="t.value"
                      type="button"
                      :data-testid="`tier-btn-${t.value.toLowerCase()}`"
                      class="py-1 px-2 rounded-md text-xs font-medium transition-[color,background-color,border-color,box-shadow,transform,opacity] cursor-pointer text-center"
                      :class="[
                        form.tier === t.value
                          ? 'bg-slate-900 text-white shadow-2xs font-semibold'
                          : 'text-slate-600 hover:text-slate-900 hover:bg-white/50'
                      ]"
                      @click="form.tier = t.value"
                    >
                      {{ t.label }}
                    </button>
                  </div>
                </div>
              </div>

              <!-- 上下文窗口 (Context Window) 按钮选项组 (同一行2列) -->
              <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-center">
                <label class="sm:col-span-3 text-slate-700 font-medium text-xs">上下文窗口</label>
                <div class="sm:col-span-9">
                  <div
                    class="flex flex-wrap items-center gap-1.5 p-1 bg-slate-100/90 rounded-lg select-none border border-slate-200/70"
                    data-testid="context-window-buttons"
                  >
                    <button
                      v-for="p in CONTEXT_PRESETS"
                      :key="p"
                      type="button"
                      :data-testid="`context-btn-${p}`"
                      class="flex-1 py-1 px-2 rounded-md text-xs font-medium transition-[color,background-color,border-color,box-shadow,transform,opacity] cursor-pointer text-center"
                      :class="[
                        !isCustomContext && form.context_window?.toLowerCase() === p.toLowerCase()
                          ? 'bg-slate-900 text-white shadow-2xs font-semibold'
                          : 'text-slate-600 hover:text-slate-900 hover:bg-white/50'
                      ]"
                      @click="setContextPreset(p)"
                    >
                      {{ p.toUpperCase() }}
                    </button>
                    <button
                      type="button"
                      data-testid="context-btn-custom"
                      class="py-1 px-3 rounded-md text-xs font-medium transition-[color,background-color,border-color,box-shadow,transform,opacity] cursor-pointer text-center"
                      :class="[
                        isCustomContext
                          ? 'bg-slate-900 text-white shadow-2xs font-semibold'
                          : 'text-slate-600 hover:text-slate-900 hover:bg-white/50'
                      ]"
                      @click="selectCustomContext"
                    >
                      自定义
                    </button>
                  </div>

                  <UiCollapsible :open="isCustomContext">
                    <input
                      v-model="form.context_window"
                      type="text"
                      placeholder="输入自定义上下文容量，例如: 256k"
                      class="w-full bg-white border border-slate-200/80 rounded-lg px-3 py-1.5 text-xs text-slate-800 focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500 mt-1"
                      data-testid="model-context-window-input"
                    />
                  </UiCollapsible>
                </div>
              </div>

              <!-- 最大输出上限 (Max Output) -->
              <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-center">
                <label class="sm:col-span-3 text-slate-700 font-medium text-xs flex items-center gap-1">
                  <span>最大输出上限</span>
                  <UiTooltip content="模型单次输出 token 上限；思考 token 与正文/JSON 输出共用此预算">
                    <Icons name="info" size="12" class="text-slate-400 cursor-pointer" />
                  </UiTooltip>
                </label>
                <div class="sm:col-span-9">
                  <input
                    v-model="form.max_output"
                    type="text"
                    placeholder="例如: 128k"
                    class="w-full bg-white border border-slate-200/80 rounded-lg px-3 py-1.5 text-xs text-slate-800 focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                    data-testid="model-max-output-input"
                  />
                  <div class="mt-1 text-[11px] text-slate-400">默认 128K，可按模型上限调整（思考与正文/JSON 共用输出预算）</div>
                </div>
              </div>

              <!-- 思考强度按钮组 (支持 Off, Low, Medium, High, Max 映射) -->
              <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-center">
                <label class="sm:col-span-3 text-slate-700 font-medium text-xs flex items-center gap-1">
                  <span>思考强度映射</span>
                  <UiTooltip content="设置模型思考强度映射（支持 Off/Low/Medium/High/Max，支持将模型的 xhigh/ultra 映射为 Max/High 级别）">
                    <Icons name="info" size="12" class="text-slate-400 cursor-pointer" />
                  </UiTooltip>
                </label>
                <div class="sm:col-span-9">
                  <ThinkingEffortSelect
                    v-model:default-effort="form.thinking_default"
                    :disabled="!adminWriteEnabled"
                  />
                  <div class="mt-2 pt-2 border-t border-slate-200/60">
                    <ThinkingEffortMapEditor
                      v-model="form.thinking_efforts"
                      :disabled="!adminWriteEnabled"
                    />
                  </div>
                  <div class="mt-1 text-[11px] text-slate-400">
                    提示：未配置时默认映射为 High；超深度模型（如 xhigh/ultra）可映射为 Max/High。
                  </div>
                </div>
              </div>

              <!-- 支持模态类型拆解 (按两列分别排列) -->
              <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-center" data-testid="model-modalities-section">
                <label class="sm:col-span-3 text-slate-700 font-medium text-xs">模态支持</label>
                <div class="sm:col-span-9 grid grid-cols-1 sm:grid-cols-2 gap-3">
                  <!-- 输入模态列 -->
                  <div class="flex items-center justify-between p-2.5 bg-slate-100/70 rounded-lg border border-slate-200/60" data-testid="model-input-modalities">
                    <span class="text-xs text-slate-700 font-medium select-none">输入:</span>
                    <div class="flex items-center gap-1.5">
                      <UiTooltip
                        v-for="m in MODALITIES"
                        :key="`in-${m.id}`"
                        :content="`输入支持: ${m.label} (点击切换)`"
                      >
                        <button
                          type="button"
                          :data-testid="`input-modality-btn-${m.id}`"
                          class="h-7 w-7 rounded-md flex items-center justify-center transition-[color,background-color,border-color,box-shadow,transform,opacity] cursor-pointer"
                          :class="[
                            form.input_types.includes(m.id)
                              ? 'bg-slate-900 text-white shadow-2xs font-semibold'
                              : 'bg-white text-slate-400 hover:text-slate-700 hover:bg-slate-50 border border-slate-200/60'
                          ]"
                          @click="toggleInputModality(m.id)"
                        >
                          <Icons :name="m.icon" size="14" />
                        </button>
                      </UiTooltip>
                    </div>
                  </div>

                  <!-- 输出模态列 -->
                  <div class="flex items-center justify-between p-2.5 bg-slate-100/70 rounded-lg border border-slate-200/60" data-testid="model-output-modalities">
                    <span class="text-xs text-slate-700 font-medium select-none">输出:</span>
                    <div class="flex items-center gap-1.5">
                      <UiTooltip
                        v-for="m in MODALITIES"
                        :key="`out-${m.id}`"
                        :content="`输出支持: ${m.label} (点击切换)`"
                      >
                        <button
                          type="button"
                          :data-testid="`output-modality-btn-${m.id}`"
                          class="h-7 w-7 rounded-md flex items-center justify-center transition-[color,background-color,border-color,box-shadow,transform,opacity] cursor-pointer"
                          :class="[
                            form.output_types.includes(m.id)
                              ? 'bg-slate-900 text-white shadow-2xs font-semibold'
                              : 'bg-white text-slate-400 hover:text-slate-700 hover:bg-slate-50 border border-slate-200/60'
                          ]"
                          @click="toggleOutputModality(m.id)"
                        >
                          <Icons :name="m.icon" size="14" />
                        </button>
                      </UiTooltip>
                    </div>
                  </div>
                </div>
              </div>

              <!-- 下级折叠层级：标题直接是“高级” -->
              <div class="pt-1">
                <button
                  type="button"
                  class="text-xs font-semibold text-slate-600 hover:text-slate-900 inline-flex items-center gap-1 cursor-pointer py-1 select-none"
                  data-testid="toggle-advanced-btn"
                  @click="showAdvanced = !showAdvanced"
                >
                  <Icons :name="showAdvanced ? 'chevron-down' : 'chevron-right'" size="12" />
                  高级
                </button>

                <UiCollapsible :open="showAdvanced">
                  <div class="p-3.5 bg-slate-100/70 backdrop-blur-xs rounded-lg space-y-3.5 mt-1.5 border border-slate-200/60">
                    <!-- 3 种底层协议选项 (同一行2列) -->
                    <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-center">
                      <label class="sm:col-span-3 text-slate-600 font-medium text-xs">协议覆盖</label>
                      <div class="sm:col-span-9">
                        <div class="flex flex-wrap gap-1.5" data-testid="model-protocol-options">
                          <button
                            v-for="opt in PROTOCOL_OPTIONS"
                            :key="opt.value"
                            type="button"
                            :data-testid="`model-proto-${opt.value}`"
                            class="px-2.5 py-1 rounded-md text-xs font-medium transition-[color,background-color,border-color,box-shadow,transform,opacity] cursor-pointer border"
                            :class="[
                              form.protocol === opt.value
                                ? 'bg-slate-900 text-white border-slate-900 shadow-2xs font-semibold'
                                : 'bg-white text-slate-600 border-slate-200 hover:border-slate-300'
                            ]"
                            @click="selectProtocol(opt.value)"
                          >
                            {{ opt.label }}
                          </button>
                        </div>
                        <p class="text-3xs text-slate-400 mt-1">未选中时继承服务商默认协议；点击已选协议可取消选择。</p>
                      </div>
                    </div>

                    <!-- 专属 base_url 输入框 (同一行2列) -->
                    <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-center">
                      <label class="sm:col-span-3 text-slate-600 font-medium text-xs">Base URL</label>
                      <div class="sm:col-span-9">
                        <input
                          v-model="form.base_url"
                          type="text"
                          placeholder="例如: https://api.openai.com/v1 或留空继承服务商配置"
                          class="w-full bg-white border border-slate-200/80 rounded-lg px-2.5 py-1.5 text-xs text-slate-800 focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                          data-testid="model-base-url-input"
                        />
                      </div>
                    </div>

                    <!-- 走代理开关 (同一行2列)：开=该模型经代理拨上游，关=直连/继承服务商 -->
                    <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-center">
                      <label class="sm:col-span-3 text-slate-600 font-medium text-xs">
                        <span class="flex items-center gap-1">
                          <span>走代理</span>
                          <UiTooltip content="开启后该模型经下方代理地址拨上游（默认本机 pproxy http://127.0.0.1:8899）；关闭则直连。留空继承服务商配置。">
                            <Icons name="info" size="12" class="text-slate-400 cursor-pointer" />
                          </UiTooltip>
                        </span>
                      </label>
                      <div class="sm:col-span-9">
                        <label class="inline-flex items-center gap-1.5 text-xs text-slate-600 select-none cursor-pointer">
                          <input
                            v-model="proxyEnabled"
                            type="checkbox"
                            class="rounded border-slate-300 text-slate-900 focus:ring-0 cursor-pointer"
                            data-testid="model-proxy-enabled"
                          />
                          <span>{{ proxyEnabled ? '经代理拨上游' : '直连' }}</span>
                        </label>
                        <input
                          v-if="proxyEnabled"
                          v-model="form.proxy"
                          type="text"
                          placeholder="例如: http://127.0.0.1:8899"
                          class="mt-1.5 w-full bg-white border border-slate-200/80 rounded-lg px-2.5 py-1.5 text-xs text-slate-800 focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                          data-testid="model-proxy-input"
                        />
                        <p v-else class="text-3xs text-slate-400 mt-1">关闭 = 直连；需要该模型经代理（如 pproxy 出海）访问上游时打开此开关。</p>
                      </div>
                    </div>

                    <!-- 路由优先级 (数值越大越优先；与其他服务商同名模型比较) -->
                    <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-center">
                      <label class="sm:col-span-3 text-slate-600 font-medium text-xs">
                        <span class="flex items-center gap-1">
                          <span>路由优先级</span>
                          <UiTooltip content="数值越大，同名模型跨服务商时越优先被尝试（优先于价格/延迟等策略评分）。留空为 0。">
                            <Icons name="info" size="12" class="text-slate-400 cursor-pointer" />
                          </UiTooltip>
                        </span>
                      </label>
                      <div class="sm:col-span-9">
                        <input
                          v-model="form.priority"
                          type="text"
                          inputmode="numeric"
                          placeholder="例如 10（留空 = 0，无偏好）"
                          class="w-full bg-white border border-slate-200/80 rounded-lg px-2.5 py-1.5 text-xs text-slate-800 focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                          data-testid="model-priority-input"
                        />
                      </div>
                    </div>
                    <!-- 默认采样参数 (请求未传时生效，同一行2列) -->
                    <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-center">
                      <label class="sm:col-span-3 text-slate-600 font-medium text-xs">默认采样</label>
                      <div class="sm:col-span-9 grid grid-cols-2 gap-2">
                        <div>
                          <input
                            v-model="form.temperature"
                            type="text"
                            inputmode="decimal"
                            placeholder="Temperature 如 0.7"
                            class="w-full bg-white border border-slate-200/80 rounded-lg px-2.5 py-1.5 text-xs text-slate-800 focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                            data-testid="model-temperature-input"
                          />
                        </div>
                        <div>
                          <input
                            v-model="form.top_p"
                            type="text"
                            inputmode="decimal"
                            placeholder="Top P 如 0.9"
                            class="w-full bg-white border border-slate-200/80 rounded-lg px-2.5 py-1.5 text-xs text-slate-800 focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                            data-testid="model-top-p-input"
                          />
                        </div>
                      </div>
                    </div>
                    <!-- 路由优先级 (数值越大越优先；与其他服务商同名模型比较) -->
                    <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-center">
                      <label class="sm:col-span-3 text-slate-600 font-medium text-xs">
                        <span class="flex items-center gap-1">
                          <span>路由优先级</span>
                          <UiTooltip content="数值越大，同名模型跨服务商时越优先被尝试（优先于价格/延迟等策略评分）。留空为 0。">
                            <Icons name="info" size="12" class="text-slate-400 cursor-pointer" />
                          </UiTooltip>
                        </span>
                      </label>
                      <div class="sm:col-span-9">
                        <input
                          v-model="form.priority"
                          type="text"
                          inputmode="numeric"
                          placeholder="例如 10（留空 = 0，无偏好）"
                          class="w-full bg-white border border-slate-200/80 rounded-lg px-2.5 py-1.5 text-xs text-slate-800 focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                          data-testid="model-priority-input"
                        />
                      </div>
                    </div>

                    <!-- 频率限额 (RPM/TPM/窗口秒数/并发，同一行2列) -->
                    <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-start pt-1">
                      <div class="sm:col-span-3 text-slate-600 font-medium text-xs pt-1.5">
                        <span class="flex items-center gap-1">
                          <span>频率限额</span>
                          <UiTooltip content="每 key 短窗限额（RPM/TPM/窗口秒数/并发）。留空 = 未配置（继承服务商默认）。cached token 是否计入 TPM 可按上游口径勾选。">
                            <Icons name="info" size="12" class="text-slate-400 cursor-pointer" />
                          </UiTooltip>
                        </span>
                        <p class="text-3xs text-slate-400 font-normal mt-0.5">RPM/TPM/窗口/并发</p>
                      </div>
                      <div class="sm:col-span-9 grid grid-cols-2 gap-2.5" data-testid="model-rate-limits">
                        <div>
                          <label class="block text-slate-500 mb-0.5 text-3xs">RPM（每分钟请求数）</label>
                          <input
                            v-model="form.rate_limits.rpm"
                            type="text"
                            inputmode="numeric"
                            placeholder="如 10"
                            class="w-full bg-white border border-slate-200/80 rounded px-2.5 py-1 text-xs text-slate-800 font-mono focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                            data-testid="model-rpm-input"
                          />
                        </div>
                        <div>
                          <label class="block text-slate-500 mb-0.5 text-3xs">TPM（每分钟 token 数）</label>
                          <input
                            v-model="form.rate_limits.tpm"
                            type="text"
                            inputmode="numeric"
                            placeholder="如 100000"
                            class="w-full bg-white border border-slate-200/80 rounded px-2.5 py-1 text-xs text-slate-800 font-mono focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                            data-testid="model-tpm-input"
                          />
                        </div>
                        <div>
                          <label class="block text-slate-500 mb-0.5 text-3xs">窗口秒数</label>
                          <input
                            v-model="form.rate_limits.window_secs"
                            type="text"
                            inputmode="numeric"
                            placeholder="默认 60"
                            class="w-full bg-white border border-slate-200/80 rounded px-2.5 py-1 text-xs text-slate-800 font-mono focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                            data-testid="model-window-secs-input"
                          />
                        </div>
                        <div>
                          <label class="block text-slate-500 mb-0.5 text-3xs">并发上限</label>
                          <input
                            v-model="form.rate_limits.concurrency"
                            type="text"
                            inputmode="numeric"
                            placeholder="如 4"
                            class="w-full bg-white border border-slate-200/80 rounded px-2.5 py-1 text-xs text-slate-800 font-mono focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                            data-testid="model-concurrency-input"
                          />
                        </div>
                        <label class="col-span-2 inline-flex items-center gap-1.5 text-xs text-slate-600 select-none cursor-pointer pt-0.5">
                          <input
                            v-model="form.rate_limits.count_cached"
                            type="checkbox"
                            class="rounded border-slate-300 text-slate-900 focus:ring-0 cursor-pointer"
                            data-testid="model-count-cached-input"
                          />
                          <span>缓存 token 计入 TPM</span>
                        </label>
                        <div class="col-span-2 flex items-center gap-2 pt-0.5">
                          <button
                            type="button"
                            class="text-3xs text-slate-400 hover:text-rose-600 underline underline-offset-2 cursor-pointer transition-colors"
                            data-testid="model-rate-limits-clear"
                            @click.prevent="clearRateLimits()"
                          >
                            清除限额（置回未配置）
                          </button>
                        </div>
                      </div>
                    </div>

                    <!-- 生命周期 / 有效期 (可选，用于限时免费模型自动下线) -->
                    <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-start pt-1">
                      <div class="sm:col-span-3 text-slate-600 font-medium text-xs pt-1.5">
                        <span class="flex items-center gap-1">
                          <span>有效期</span>
                          <UiTooltip content="可选 RFC 3339 UTC 过期时间（如 2027-01-31T00:00:00Z）。到期后自动从路由与 /v1/models 下线，留空表示永久有效。">
                            <Icons name="info" size="12" class="text-slate-400 cursor-pointer" />
                          </UiTooltip>
                        </span>
                      </div>
                      <div class="sm:col-span-9 space-y-2">
                        <div class="flex flex-wrap items-center gap-1.5">
                          <button
                            v-for="preset in TTL_PRESETS"
                            :key="preset.testid"
                            type="button"
                            :data-testid="preset.testid"
                            class="px-2 py-0.5 rounded-md text-xs font-medium border transition-colors cursor-pointer"
                            :class="[
                              preset.days === 0 && !form.expires_at.trim()
                                ? 'bg-slate-900 text-white border-slate-900'
                                : 'bg-white text-slate-600 border-slate-200 hover:border-slate-300'
                            ]"
                            @click="applyTtlPreset(preset.days)"
                          >
                            {{ preset.label }}
                          </button>
                        </div>
                        <input
                          v-model="form.expires_at"
                          type="text"
                          placeholder="留空 = 永久有效；或填 RFC 3339 UTC 如 2027-01-31T00:00:00Z"
                          class="w-full bg-white border border-slate-200/80 rounded-lg px-2.5 py-1.5 text-xs text-slate-800 font-mono focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                          data-testid="model-expires-at-input"
                        />
                        <input
                          v-model="form.lifecycle_note"
                          type="text"
                          maxlength="512"
                          placeholder="生命周期备注（选填，如：限免活动截止 1 月底）"
                          class="w-full bg-white border border-slate-200/80 rounded-lg px-2.5 py-1.5 text-xs text-slate-800 focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                          data-testid="model-lifecycle-note-input"
                        />
                      </div>
                    </div>

                    <!-- 价格与峰谷模式 (同一行2列：默认价格为谷价，可添加峰价时段) -->
                    <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 sm:gap-4 items-start pt-1">
                      <div class="sm:col-span-3 text-slate-600 font-medium text-xs pt-1.5">
                        <span>价格</span>
                        <p class="text-3xs text-slate-400 font-normal mt-0.5">￥/M tokens</p>
                      </div>
                      <div class="sm:col-span-9 space-y-3">
                        <!-- 默认价格 (谷价) 基础价格卡片 -->
                        <div class="p-3 bg-slate-100/60 rounded-lg border border-slate-200/60">
                          <div class="flex items-center justify-between mb-2">
                            <span class="text-xs font-semibold text-slate-800 flex items-center gap-1">
                              <span>默认价格（谷价）</span>
                              <UiTooltip content="未进入峰价特别时段或非峰价周末时，统一按此单价计费">
                                <Icons name="info" size="12" class="text-slate-400 cursor-pointer" />
                              </UiTooltip>
                            </span>
                            <span class="text-3xs text-slate-400 font-mono">常规/非高峰</span>
                          </div>
                          <div class="grid grid-cols-3 gap-2.5">
                            <div>
                              <label class="block text-slate-500 mb-0.5 text-3xs">输入单价</label>
                              <input
                                v-model="form.input_price"
                                type="text"
                                inputmode="decimal"
                                placeholder="0.00"
                                class="w-full bg-white border border-slate-200/80 rounded px-2.5 py-1 text-xs text-slate-800 font-mono focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                                data-testid="model-input-price-input"
                              />
                            </div>
                            <div>
                              <label class="block text-slate-500 mb-0.5 text-3xs">缓存单价</label>
                              <input
                                v-model="form.cached_price"
                                type="text"
                                inputmode="decimal"
                                placeholder="0.00"
                                class="w-full bg-white border border-slate-200/80 rounded px-2.5 py-1 text-xs text-slate-800 font-mono focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                                data-testid="model-cached-price-input"
                              />
                            </div>
                            <div>
                              <label class="block text-slate-500 mb-0.5 text-3xs">输出单价</label>
                              <input
                                v-model="form.output_price"
                                type="text"
                                inputmode="decimal"
                                placeholder="0.00"
                                class="w-full bg-white border border-slate-200/80 rounded px-2.5 py-1 text-xs text-slate-800 font-mono focus:outline-none focus:ring-2 focus:ring-brand-500/15 focus:border-brand-500"
                                data-testid="model-output-price-input"
                              />
                            </div>
                          </div>
                        </div>

                        <!-- 峰价特别时段列表与添加按钮 (无空白行，用户点击添加时增加) -->
                        <div class="space-y-2.5">
                          <div v-if="form.pricing_periods.length > 0" class="flex items-center justify-between text-xs text-slate-700 font-medium">
                            <span class="flex items-center gap-1">
                              <span class="w-1.5 h-1.5 rounded-full bg-amber-500"></span>
                              峰价特别时段
                            </span>
                            <span class="text-3xs text-slate-400">仅在指定时段执行以下单价</span>
                          </div>

                          <div
                            v-for="(period, pIdx) in form.pricing_periods"
                            :key="`period-${pIdx}`"
                            class="p-2.5 bg-white/80 rounded-lg border border-slate-200/70 text-xs space-y-2"
                          >
                            <div class="flex flex-wrap items-center gap-2.5 justify-between">
                              <!-- 0-23整点时段选择器与包含周末勾选 -->
                              <div class="flex items-center gap-2 shrink-0">
                                <span class="text-xs text-amber-700 font-medium bg-amber-50 px-1.5 py-0.5 rounded border border-amber-200/60">峰时</span>
                                <HourRangePicker
                                  v-model:start-time="period.start_time"
                                  v-model:end-time="period.end_time"
                                />
                                <label class="inline-flex items-center gap-1 text-xs text-slate-600 select-none cursor-pointer">
                                  <input
                                    v-model="period.include_weekends"
                                    type="checkbox"
                                    class="rounded border-slate-300 text-slate-900 focus:ring-0 cursor-pointer"
                                  />
                                  <span>包含周末</span>
                                </label>
                              </div>

                              <!-- 紧凑单价输入框 (输入、缓存、输出单价并排一行) -->
                              <div class="flex items-center gap-2.5 grow sm:grow-0 justify-end">
                                <div class="flex items-center gap-1">
                                  <span class="text-3xs text-slate-500 shrink-0 font-medium">输入:</span>
                                  <input
                                    v-model="period.input_price"
                                    type="text"
                                    inputmode="decimal"
                                    placeholder="0.00"
                                    class="w-16 bg-white border border-slate-200 rounded px-1.5 py-1 text-xs text-slate-800 font-mono text-right"
                                  />
                                </div>
                                <div class="flex items-center gap-1">
                                  <span class="text-3xs text-slate-500 shrink-0 font-medium">缓存:</span>
                                  <input
                                    v-model="period.cached_price"
                                    type="text"
                                    inputmode="decimal"
                                    placeholder="0.00"
                                    class="w-16 bg-white border border-slate-200 rounded px-1.5 py-1 text-xs text-slate-800 font-mono text-right"
                                  />
                                </div>
                                <div class="flex items-center gap-1">
                                  <span class="text-3xs text-slate-500 shrink-0 font-medium">输出:</span>
                                  <input
                                    v-model="period.output_price"
                                    type="text"
                                    inputmode="decimal"
                                    placeholder="0.00"
                                    class="w-16 bg-white border border-slate-200 rounded px-1.5 py-1 text-xs text-slate-800 font-mono text-right"
                                  />
                                </div>

                                <button
                                  type="button"
                                  class="text-slate-400 hover:text-rose-600 p-1 cursor-pointer ml-0.5 shrink-0"
                                  title="删除峰价时段"
                                  @click="removePricingPeriod(pIdx)"
                                >
                                  <Icons name="trash" size="13" />
                                </button>
                              </div>
                            </div>
                          </div>

                          <button
                            type="button"
                            class="w-full py-1.5 border border-dashed border-slate-300 hover:border-slate-400 rounded-lg text-xs text-slate-600 hover:text-slate-900 flex items-center justify-center gap-1 cursor-pointer bg-slate-50/50"
                            @click="addPricingPeriod"
                          >
                            <Icons name="plus" size="13" />
                            添加峰价特别时段
                          </button>
                        </div>
                      </div>
                    </div>
                  </div>
                </UiCollapsible>
              </div>

              <div class="flex items-center justify-end gap-2 pt-2 border-t border-slate-100">
                <UiButton variant="ghost" size="sm" @click="cancelForm">
                  取消
                </UiButton>
                <UiButton
                  type="submit"
                  size="sm"
                  :disabled="submitting || !adminWriteEnabled"
                  data-testid="update-model-btn"
                >
                  {{ submitting ? '保存中...' : '更新' }}
                </UiButton>
              </div>
            </form>
          </div>
        </UiCollapsible>
      </div>
    </div>
    </div>
    </UiCollapsible>

    <!-- 上游模型多选弹窗 -->
    <UpstreamModelPicker
      v-if="pickerOpen"
      :provider-name="providerName"
      :models="pickerModels"
      :existing-names="models.map((m) => m.name)"
      :submitting="batchSubmitting"
      :progress="batchProgress"
      @confirm="handlePickerConfirm"
      @close="pickerOpen = false"
    />
  </div>
</template>
