<script setup lang="ts">
import { computed, ref, watch } from 'vue';
import Icons from '../ui/Icons.vue';
import UiBadge from '../ui/UiBadge.vue';
import UiButton from '../ui/UiButton.vue';
import type { AggregateModelView, ModelView } from '../../types/admin';

const props = defineProps<{
  adminWriteEnabled: boolean;
  aggregateModels?: AggregateModelView[];
  allModels?: ModelView[];
}>();

const emit = defineEmits<{
  (e: 'updateAggregateModels', models: AggregateModelView[]): Promise<void>;
}>();

const DEFAULT_COOLDOWN_SECS = 90;

const localModels = ref<AggregateModelView[]>(clone(props.aggregateModels || []));
const saving = ref(false);
const formError = ref<string | null>(null);

function clone(list: AggregateModelView[]): AggregateModelView[] {
  return list.map((m) => ({
    name: m.name,
    chain: [...m.chain],
    cooldown_secs: m.cooldown_secs,
  }));
}

watch(
  () => props.aggregateModels,
  (val) => {
    if (val) localModels.value = clone(val);
  },
  { deep: true },
);

const isDirty = computed(() => {
  const orig = props.aggregateModels || [];
  return JSON.stringify(orig) !== JSON.stringify(localModels.value);
});

const providerOptions = computed(() => {
  const set = new Set<string>();
  for (const m of props.allModels || []) {
    if (m.provider) set.add(m.provider);
  }
  return [...set].sort();
});

function modelsForProvider(provider: string): string[] {
  return (props.allModels || [])
    .filter((m) => m.provider === provider)
    .map((m) => m.name);
}

function splitEntry(entry: string): { provider: string; model: string } {
  const i = entry.indexOf('/');
  if (i < 0) return { provider: '', model: entry };
  return { provider: entry.slice(0, i), model: entry.slice(i + 1) };
}

function composeEntry(provider: string, model: string): string {
  if (!provider) return model;
  if (!model) return provider;
  return `${provider}/${model}`;
}

function entryProviders(entry: string): string[] {
  const { provider } = splitEntry(entry);
  const opts = providerOptions.value;
  return provider && !opts.includes(provider) ? [provider, ...opts] : opts;
}

function entryModels(entry: string): string[] {
  const { provider, model } = splitEntry(entry);
  const opts = modelsForProvider(provider);
  return model && !opts.includes(model) ? [model, ...opts] : opts;
}

const hasDuplicateName = computed(() => {
  const seen = new Set<string>();
  for (const m of localModels.value) {
    const key = m.name.trim().toLowerCase();
    if (!key) continue;
    if (seen.has(key)) return true;
    seen.add(key);
  }
  return false;
});

const canSave = computed(
  () =>
    props.adminWriteEnabled &&
    !saving.value &&
    !hasDuplicateName.value &&
    localModels.value.every((m) => m.name.trim().length > 0),
);

function addModel() {
  if (!props.adminWriteEnabled) return;
  const used = new Set(localModels.value.map((m) => m.name));
  let name = 'deepseek-free';
  let seq = 2;
  while (used.has(name)) {
    name = `deepseek-free-${seq}`;
    seq += 1;
  }
  localModels.value = [
    ...localModels.value,
    { name, chain: [], cooldown_secs: DEFAULT_COOLDOWN_SECS },
  ];
}

function removeModel(index: number) {
  if (!props.adminWriteEnabled) return;
  const list = [...localModels.value];
  list.splice(index, 1);
  localModels.value = list;
}

function addChainEntry(modelIndex: number) {
  if (!props.adminWriteEnabled) return;
  const list = [...localModels.value];
  const entry = list[modelIndex];
  const firstProvider = providerOptions.value[0] || '';
  const firstModel = modelsForProvider(firstProvider)[0] || '';
  entry.chain = [...entry.chain, composeEntry(firstProvider, firstModel)];
  localModels.value = list;
}

function removeChainEntry(modelIndex: number, entryIndex: number) {
  if (!props.adminWriteEnabled) return;
  const list = [...localModels.value];
  const entry = list[modelIndex];
  const chain = [...entry.chain];
  chain.splice(entryIndex, 1);
  entry.chain = chain;
  localModels.value = list;
}

function moveChainEntry(modelIndex: number, entryIndex: number, delta: -1 | 1) {
  if (!props.adminWriteEnabled) return;
  const list = [...localModels.value];
  const entry = list[modelIndex];
  const target = entryIndex + delta;
  if (target < 0 || target >= entry.chain.length) return;
  const chain = [...entry.chain];
  const [moved] = chain.splice(entryIndex, 1);
  chain.splice(target, 0, moved);
  entry.chain = chain;
  localModels.value = list;
}

function setChainProvider(modelIndex: number, entryIndex: number, provider: string) {
  const list = [...localModels.value];
  const entry = list[modelIndex];
  const chain = [...entry.chain];
  const current = splitEntry(chain[entryIndex] || '');
  const candidates = modelsForProvider(provider);
  const nextModel = candidates.includes(current.model) ? current.model : candidates[0] || '';
  chain[entryIndex] = composeEntry(provider, nextModel);
  entry.chain = chain;
  localModels.value = list;
}

function setChainModel(modelIndex: number, entryIndex: number, model: string) {
  const list = [...localModels.value];
  const entry = list[modelIndex];
  const chain = [...entry.chain];
  const { provider } = splitEntry(chain[entryIndex] || '');
  chain[entryIndex] = composeEntry(provider, model);
  entry.chain = chain;
  localModels.value = list;
}

function setCooldown(modelIndex: number, raw: string) {
  const list = [...localModels.value];
  const entry = list[modelIndex];
  const parsed = Number.parseInt(raw, 10);
  entry.cooldown_secs = Number.isFinite(parsed) && parsed > 0 ? parsed : 1;
  localModels.value = list;
}

async function handleSave() {
  if (!canSave.value) return;
  const invalid = localModels.value.find((m) => m.chain.length === 0);
  if (invalid) {
    formError.value = `聚合模型 '${invalid.name}' 至少要有一个链项`;
    return;
  }
  const payload = localModels.value.map((m) => ({
    ...m,
    name: m.name.trim(),
    chain: m.chain.map((c) => c.trim()).filter((c) => c.length > 0),
  }));
  formError.value = null;
  saving.value = true;
  try {
    await emit('updateAggregateModels', payload);
  } catch (err: unknown) {
    formError.value = err instanceof Error ? err.message : String(err);
  } finally {
    saving.value = false;
  }
}
</script>

<template>
  <section class="swiss-card overflow-hidden">
    <!-- 顶部标题与操作栏 -->
    <div class="px-6 py-5 flex flex-wrap items-start justify-between gap-4 border-b border-[var(--border-row)]">
      <div class="space-y-1 min-w-0">
        <div class="flex flex-wrap items-center gap-2.5">
          <h2 class="text-[15px] font-semibold text-[var(--text-primary)] tracking-[-0.01em] flex items-center gap-2">
            <Icons name="layers" size="16" class="text-[var(--accent-primary)]" />
            聚合模型（优先级链）
          </h2>
          <span class="text-xs text-[var(--text-muted)] tabular-nums">
            {{ localModels.length }} 组
          </span>
          <UiBadge v-if="isDirty" variant="warning" dot class="text-[11px]">
            未保存
          </UiBadge>
        </div>
        <p class="text-xs text-[var(--text-muted)] leading-relaxed">
          将虚拟模型名映射到有序 <code class="px-1.5 py-0.5 bg-[var(--surface-inset)] rounded text-[var(--text-primary)] font-mono text-[11px]">provider/model</code> 链；主力失败进入冷却期并由下一项接管，到期自动回主。
        </p>
      </div>

      <div class="flex items-center gap-2 shrink-0">
        <UiButton
          variant="outline"
          size="sm"
          data-testid="aggregate-model-add"
          :disabled="!adminWriteEnabled"
          @click="addModel"
        >
          <Icons name="plus" size="14" />
          新建聚合模型
        </UiButton>
        <UiButton
          variant="default"
          size="sm"
          data-testid="aggregate-model-save"
          :disabled="!canSave"
          @click="handleSave"
        >
          <Icons v-if="saving" name="refresh" size="14" class="animate-spin" />
          <Icons v-else name="check" size="14" />
          保存聚合配置
        </UiButton>
      </div>
    </div>

    <!-- 校验提示条 -->
    <div
      v-if="hasDuplicateName || formError"
      class="px-6 py-3 bg-[var(--status-danger-bg)] border-b border-[var(--status-danger-border)] text-xs text-[var(--status-danger-fg)] space-y-1"
    >
      <p v-if="hasDuplicateName" data-testid="aggregate-model-duplicate-error">
        聚合模型名重复：每个虚拟名必须唯一。
      </p>
      <p v-if="formError" data-testid="aggregate-model-error">
        {{ formError }}
      </p>
    </div>

    <!-- 空状态 -->
    <div
      v-if="localModels.length === 0"
      class="p-6"
      data-testid="aggregate-model-empty"
    >
      <div class="text-center py-10 rounded-xl bg-[var(--surface-inset)] text-[var(--text-muted)] text-xs">
        暂无聚合模型。点击「新建聚合模型」即可配置主力优先、异源兜底与冷却回主策略。
      </div>
    </div>

    <!-- 单层分隔列表：去掉多层嵌套边框 -->
    <div v-else class="divide-y divide-[var(--border-row)]">
      <div
        v-for="(model, modelIndex) in localModels"
        :key="`aggregate-${modelIndex}`"
        class="px-6 py-5 space-y-3.5"
        data-testid="aggregate-model-card"
      >
        <div class="flex flex-wrap items-center gap-2.5">
          <input
            :value="model.name"
            data-testid="aggregate-model-name"
            placeholder="虚拟模型名，如 deepseek-free"
            :disabled="!adminWriteEnabled"
            class="flex-1 min-w-[200px] bg-[var(--surface-inset)] border border-transparent hover:border-[var(--border-subtle)] rounded-lg px-3 py-1.5 text-[13px] font-mono font-medium text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:outline-none focus:bg-[var(--surface-elevated)] focus:border-[var(--focus-ring)] transition-colors"
            @input="model.name = ($event.target as HTMLInputElement).value"
          />
          <label class="inline-flex items-center gap-1.5 text-xs text-[var(--text-muted)] bg-[var(--surface-inset)] rounded-lg px-2.5 py-1">
            <span>冷却</span>
            <input
              :value="model.cooldown_secs"
              data-testid="aggregate-model-cooldown"
              type="number"
              min="1"
              :disabled="!adminWriteEnabled"
              class="w-14 bg-transparent text-center font-mono text-xs font-medium text-[var(--text-primary)] focus:outline-none tabular-nums"
              @input="setCooldown(modelIndex, ($event.target as HTMLInputElement).value)"
            />
            <span>秒</span>
          </label>
          <span
            class="text-[11px] text-[var(--text-muted)] px-1"
            data-testid="aggregate-model-chain-is-authorization"
          >
            链即授权
          </span>
          <UiButton
            variant="ghost"
            size="sm"
            class="h-7 px-2.5 text-xs text-[var(--text-muted)] hover:text-[var(--status-danger-fg)] hover:bg-[var(--status-danger-bg)]"
            :data-testid="`aggregate-model-remove-${modelIndex}`"
            :disabled="!adminWriteEnabled"
            @click="removeModel(modelIndex)"
          >
            删除
          </UiButton>
        </div>

        <!-- 优先级链：无边框轻凹槽 + 极细分隔线 -->
        <div class="rounded-xl bg-[var(--surface-inset)] p-2 space-y-1.5">
          <div class="flex items-center justify-between text-[11px] font-medium text-[var(--text-muted)] px-2 pt-0.5">
            <span>执行优先级链（从上到下尝试）</span>
            <span class="tabular-nums">{{ model.chain.length }} 项</span>
          </div>

          <div
            v-for="(entry, entryIndex) in model.chain"
            :key="`entry-${modelIndex}-${entryIndex}`"
            class="flex items-center gap-2 px-2 py-1 rounded-lg hover:bg-[var(--surface-hover)] transition-colors"
            data-testid="aggregate-chain-row"
          >
            <span
              class="w-5 h-5 rounded-md flex items-center justify-center text-[11px] font-mono font-semibold shrink-0 tabular-nums"
              :class="
                entryIndex === 0
                  ? 'bg-[var(--brand-50)] text-[var(--accent-primary)]'
                  : 'bg-[var(--surface-l2)] text-[var(--text-muted)]'
              "
            >
              {{ entryIndex + 1 }}
            </span>

            <select
              :value="splitEntry(entry).provider"
              :data-testid="`aggregate-chain-provider-${entryIndex}`"
              :disabled="!adminWriteEnabled"
              aria-label="链项 provider"
              class="w-36 shrink-0 bg-[var(--surface-elevated)] border border-[var(--border-subtle)] rounded-lg px-2.5 py-1.5 text-xs font-mono text-[var(--text-primary)] focus:outline-none focus:border-[var(--focus-ring)]"
              @change="
                setChainProvider(
                  modelIndex,
                  entryIndex,
                  ($event.target as HTMLSelectElement).value,
                )
              "
            >
              <option value="">（裸模型名）</option>
              <option v-for="p in entryProviders(entry)" :key="p" :value="p">{{ p }}</option>
            </select>

            <select
              :value="splitEntry(entry).model"
              :data-testid="`aggregate-chain-entry-${entryIndex}`"
              :disabled="!adminWriteEnabled"
              aria-label="链项模型"
              class="flex-1 min-w-0 bg-[var(--surface-elevated)] border border-[var(--border-subtle)] rounded-lg px-2.5 py-1.5 text-xs font-mono text-[var(--text-primary)] focus:outline-none focus:border-[var(--focus-ring)]"
              @change="
                setChainModel(modelIndex, entryIndex, ($event.target as HTMLSelectElement).value)
              "
            >
              <option value="">（选择模型）</option>
              <option v-for="m in entryModels(entry)" :key="m" :value="m">{{ m }}</option>
            </select>

            <UiBadge
              v-if="entryIndex === 0"
              variant="secondary"
              class="text-[10px] py-0 px-2 text-[var(--accent-primary)] bg-[var(--brand-50)] border-transparent shrink-0"
            >
              主力
            </UiBadge>

            <div class="flex items-center gap-0.5 shrink-0">
              <UiButton
                variant="ghost"
                size="sm"
                class="h-7 w-7 p-0 text-[var(--text-muted)] hover:text-[var(--text-primary)]"
                :data-testid="`aggregate-chain-up-${entryIndex}`"
                :disabled="entryIndex === 0 || !adminWriteEnabled"
                title="上移"
                :aria-label="`上移第 ${entryIndex + 1} 项`"
                @click="moveChainEntry(modelIndex, entryIndex, -1)"
              >
                <span class="text-xs font-medium">↑</span>
              </UiButton>
              <UiButton
                variant="ghost"
                size="sm"
                class="h-7 w-7 p-0 text-[var(--text-muted)] hover:text-[var(--text-primary)]"
                :data-testid="`aggregate-chain-down-${entryIndex}`"
                :disabled="entryIndex === model.chain.length - 1 || !adminWriteEnabled"
                title="下移"
                :aria-label="`下移第 ${entryIndex + 1} 项`"
                @click="moveChainEntry(modelIndex, entryIndex, 1)"
              >
                <span class="text-xs font-medium">↓</span>
              </UiButton>
              <UiButton
                variant="ghost"
                size="sm"
                class="h-7 w-7 p-0 text-[var(--text-muted)] hover:text-[var(--status-danger-fg)] hover:bg-[var(--status-danger-bg)]"
                :data-testid="`aggregate-chain-remove-${entryIndex}`"
                :disabled="!adminWriteEnabled"
                title="删除该项"
                :aria-label="`删除第 ${entryIndex + 1} 项`"
                @click="removeChainEntry(modelIndex, entryIndex)"
              >
                ×
              </UiButton>
            </div>
          </div>

          <div class="px-1 pt-0.5">
            <UiButton
              variant="ghost"
              size="sm"
              class="h-7 text-xs text-[var(--text-secondary)] hover:text-[var(--text-primary)]"
              :data-testid="`aggregate-chain-add-${modelIndex}`"
              :disabled="!adminWriteEnabled"
              @click="addChainEntry(modelIndex)"
            >
              <Icons name="plus" size="12" />
              添加链项
            </UiButton>
          </div>
        </div>
      </div>
    </div>

    <div class="px-6 py-3 border-t border-[var(--border-row)] text-[11px] text-[var(--text-muted)]">
      提示：链项写成 <code class="font-mono text-[var(--text-secondary)]">provider/model</code> 可精确区分同名上游；写成裸模型名则自动匹配任意提供该模型的服务商。
    </div>
  </section>
</template>
