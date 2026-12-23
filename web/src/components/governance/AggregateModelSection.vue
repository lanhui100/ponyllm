<script setup lang="ts">
import { computed, ref, watch } from 'vue';
import Icons from '../ui/Icons.vue';
import UiBadge from '../ui/UiBadge.vue';
import UiButton from '../ui/UiButton.vue';
import UiCollapsible from '../ui/UiCollapsible.vue';
import type { AggregateModelView, ModelView } from '../../types/admin';

const props = defineProps<{
  adminWriteEnabled: boolean;
  aggregateModels?: AggregateModelView[];
  allModels?: ModelView[];
  defaultExpanded?: boolean;
}>();

const emit = defineEmits<{
  (e: 'updateAggregateModels', models: AggregateModelView[]): Promise<void>;
}>();

const DEFAULT_COOLDOWN_SECS = 90;

const localModels = ref<AggregateModelView[]>(clone(props.aggregateModels || []));
const saving = ref(false);
const formError = ref<string | null>(null);
const sectionExpanded = ref(props.defaultExpanded ?? false);
const expandedGroups = ref<Set<number>>(new Set());

function isGroupExpanded(index: number): boolean {
  return expandedGroups.value.has(index);
}

function toggleGroup(index: number) {
  const next = new Set(expandedGroups.value);
  if (next.has(index)) {
    next.delete(index);
  } else {
    next.add(index);
  }
  expandedGroups.value = next;
}

function expandGroup(index: number) {
  if (expandedGroups.value.has(index)) return;
  const next = new Set(expandedGroups.value);
  next.add(index);
  expandedGroups.value = next;
}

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
  const nextIndex = localModels.value.length;
  localModels.value = [
    ...localModels.value,
    { name, chain: [], cooldown_secs: DEFAULT_COOLDOWN_SECS },
  ];
  sectionExpanded.value = true;
  expandGroup(nextIndex);
}

function removeModel(index: number) {
  if (!props.adminWriteEnabled) return;
  const list = [...localModels.value];
  list.splice(index, 1);
  localModels.value = list;
  const next = new Set<number>();
  for (const idx of expandedGroups.value) {
    if (idx < index) next.add(idx);
    else if (idx > index) next.add(idx - 1);
  }
  expandedGroups.value = next;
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
  const invalidIndex = localModels.value.findIndex((m) => m.chain.length === 0);
  if (invalidIndex >= 0) {
    const invalid = localModels.value[invalidIndex];
    sectionExpanded.value = true;
    expandGroup(invalidIndex);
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
    <!-- 顶部标题与操作栏（可点击展开/收起列表） -->
    <div
      class="px-6 py-5 flex flex-wrap items-start justify-between gap-4 cursor-pointer hover:bg-[var(--surface-hover)] transition-colors select-none"
      :class="sectionExpanded || hasDuplicateName || formError ? 'border-b border-[var(--border-row)]' : ''"
      data-testid="aggregate-section-header"
      @click="sectionExpanded = !sectionExpanded"
    >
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

      <div class="flex items-center gap-2 shrink-0" @click.stop>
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
        <UiButton
          variant="ghost"
          size="icon"
          data-testid="aggregate-section-collapse-toggle"
          :aria-expanded="sectionExpanded"
          :aria-label="sectionExpanded ? '收起聚合模型列表' : '展开聚合模型列表'"
          class="text-[var(--text-muted)] hover:text-[var(--text-primary)]"
          @click="sectionExpanded = !sectionExpanded"
        >
          <Icons
            name="chevron-down"
            size="16"
            class="transition-transform duration-[var(--dur-snappy)] ease-[var(--ease-out-expo)]"
            :class="sectionExpanded ? 'rotate-0' : '-rotate-90'"
          />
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

    <UiCollapsible :open="sectionExpanded" data-testid="aggregate-section-collapsible">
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

      <!-- 单层分隔列表：每组聚合模型支持独立折叠/展开 -->
      <div v-else class="divide-y divide-[var(--border-row)]">
        <div
          v-for="(model, modelIndex) in localModels"
          :key="`aggregate-${modelIndex}`"
          data-testid="aggregate-model-card"
        >
          <div
            class="px-6 py-4 flex flex-wrap items-center gap-2.5 cursor-pointer hover:bg-[var(--surface-hover)] transition-colors select-none"
            :data-testid="`aggregate-model-header-${modelIndex}`"
            @click="toggleGroup(modelIndex)"
          >
            <UiButton
              variant="ghost"
              size="icon"
              class="h-7 w-7 text-[var(--text-muted)] hover:text-[var(--text-primary)] shrink-0"
              :data-testid="`aggregate-model-toggle-${modelIndex}`"
              :aria-expanded="isGroupExpanded(modelIndex)"
              :aria-label="isGroupExpanded(modelIndex) ? '收起优先级链' : '展开优先级链'"
              @click.stop="toggleGroup(modelIndex)"
            >
              <Icons
                name="chevron-down"
                size="14"
                class="transition-transform duration-[var(--dur-snappy)] ease-[var(--ease-out-expo)]"
                :class="isGroupExpanded(modelIndex) ? 'rotate-0' : '-rotate-90'"
              />
            </UiButton>

            <input
              :value="model.name"
              data-testid="aggregate-model-name"
              placeholder="虚拟模型名，如 deepseek-free"
              :disabled="!adminWriteEnabled"
              class="flex-1 min-w-[180px] bg-[var(--surface-inset)] border border-transparent hover:border-[var(--border-subtle)] rounded-lg px-3 py-1.5 text-[13px] font-mono font-medium text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:outline-none focus:bg-[var(--surface-elevated)] focus:border-[var(--focus-ring)] transition-colors"
              @click.stop
              @input="model.name = ($event.target as HTMLInputElement).value"
            />

            <span
              v-if="!isGroupExpanded(modelIndex)"
              class="inline-flex items-center gap-1.5 text-[11px] text-[var(--text-muted)] bg-[var(--surface-inset)] border border-[var(--border-subtle)] rounded-md px-2 py-1 tabular-nums max-w-[260px]"
            >
              <span class="shrink-0">{{ model.chain.length }} 项</span>
              <span
                v-if="model.chain.length > 0"
                class="font-mono text-[var(--text-secondary)] truncate"
              >
                · {{ model.chain[0] }}
              </span>
            </span>

            <label
              class="inline-flex items-center gap-1.5 text-xs text-[var(--text-muted)] bg-[var(--surface-inset)] rounded-lg px-2.5 py-1"
              @click.stop
            >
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
              @click.stop="removeModel(modelIndex)"
            >
              删除
            </UiButton>
          </div>

          <!-- 可折叠优先级链 -->
          <UiCollapsible
            :open="isGroupExpanded(modelIndex)"
            :data-testid="`aggregate-model-collapsible-${modelIndex}`"
          >
            <div class="px-6 pb-5 pt-1">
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
          </UiCollapsible>
        </div>
      </div>

      <div class="px-6 py-3 border-t border-[var(--border-row)] text-[11px] text-[var(--text-muted)]">
        提示：链项写成 <code class="font-mono text-[var(--text-secondary)]">provider/model</code> 可精确区分同名上游；写成裸模型名则自动匹配任意提供该模型的服务商。
      </div>
    </UiCollapsible>
  </section>
</template>
