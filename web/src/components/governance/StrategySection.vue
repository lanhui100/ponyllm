<script setup lang="ts">
import { computed, ref, watch } from 'vue';
import Icons from '../ui/Icons.vue';
import { toast } from '../../composables/useToast';
import UiBadge from '../ui/UiBadge.vue';
import UiButton from '../ui/UiButton.vue';
import UiCollapsible from '../ui/UiCollapsible.vue';
import UiModal from '../ui/UiModal.vue';
import type { ModelView } from '../../types/admin';

const props = defineProps<{
  adminWriteEnabled: boolean;
  autoModels?: string[];
  /** 全量模型目录（来自 useAdminConfig.models），用于「添加候选」弹窗的复选列表。 */
  allModels?: ModelView[];
  defaultExpanded?: boolean;
}>();

const emit = defineEmits<{
  (e: 'updateAutoModels', models: string[]): Promise<void>;
}>();

const localAutoModels = ref<string[]>([...(props.autoModels || [])]);
const savingAutoModels = ref(false);
const expanded = ref(props.defaultExpanded ?? false);

const canReorder = computed(() => props.adminWriteEnabled);

const isDirty = computed(() => {
  const orig = props.autoModels || [];
  if (orig.length !== localAutoModels.value.length) return true;
  return orig.some((m, i) => m !== localAutoModels.value[i]);
});

const pickerOpen = ref(false);
const checkedModelIds = ref<string[]>([]);

const dragFromIndex = ref<number | null>(null);
const dragOverIndex = ref<number | null>(null);
const dragPosition = ref<'before' | 'after'>('before');

watch(
  () => props.autoModels,
  (val) => {
    if (val) localAutoModels.value = [...val];
  },
  { deep: true }
);

function modelKey(m: { provider?: string; name: string }): string {
  return `${m.provider ?? ''}/${m.name}`;
}

const pickerOptions = computed(() =>
  (props.allModels || []).map((m) => ({
    id: modelKey(m),
    name: m.name,
    provider: m.provider || '',
    alreadyConfigured: localAutoModels.value.includes(m.name),
  })),
);

const modelNameByKey = computed(() => {
  const map = new Map<string, string>();
  for (const m of props.allModels || []) map.set(modelKey(m), m.name);
  return map;
});

function moveUp(index: number) {
  if (!props.adminWriteEnabled || index <= 0) return;
  const list = [...localAutoModels.value];
  const item = list.splice(index, 1)[0];
  list.splice(index - 1, 0, item);
  localAutoModels.value = list;
}

function moveDown(index: number) {
  if (!props.adminWriteEnabled || index >= localAutoModels.value.length - 1) return;
  const list = [...localAutoModels.value];
  const item = list.splice(index, 1)[0];
  list.splice(index + 1, 0, item);
  localAutoModels.value = list;
}

function removeModel(index: number) {
  if (!props.adminWriteEnabled) return;
  const list = [...localAutoModels.value];
  list.splice(index, 1);
  localAutoModels.value = list;
}

function onDragStart(index: number, event?: DragEvent) {
  if (!props.adminWriteEnabled) return;
  dragFromIndex.value = index;
  if (event?.dataTransfer) {
    event.dataTransfer.effectAllowed = 'move';
    event.dataTransfer.setData('text/plain', String(index));
  }
}

function onDragOver(index: number, event?: DragEvent) {
  if (dragFromIndex.value === null) return;
  const target = event?.currentTarget as HTMLElement | null;
  if (target && typeof target.getBoundingClientRect === 'function') {
    const rect = target.getBoundingClientRect();
    const midY = (rect.top || 0) + (rect.height || 0) / 2;
    if (event && typeof event.clientY === 'number' && rect.height > 0) {
      dragPosition.value = event.clientY < midY ? 'before' : 'after';
    } else {
      dragPosition.value = dragFromIndex.value > index ? 'before' : 'after';
    }
  } else {
    dragPosition.value = dragFromIndex.value > index ? 'before' : 'after';
  }
  dragOverIndex.value = index;
}

function onDrop(index: number, event?: DragEvent) {
  const from = dragFromIndex.value;
  const pos = dragPosition.value;
  resetDrag();
  if (from === null || !props.adminWriteEnabled) return;

  let targetIndex = pos === 'before' ? index : index + 1;
  if (from < targetIndex) {
    targetIndex -= 1;
  }
  if (from === targetIndex) return;

  const list = [...localAutoModels.value];
  const [item] = list.splice(from, 1);
  list.splice(targetIndex, 0, item);
  localAutoModels.value = list;
}

function onDragEnd() {
  resetDrag();
}

function resetDrag() {
  dragFromIndex.value = null;
  dragOverIndex.value = null;
  dragPosition.value = 'before';
}

function openPicker() {
  if (!props.adminWriteEnabled) return;
  checkedModelIds.value = [];
  pickerOpen.value = true;
}

function cancelPicker() {
  pickerOpen.value = false;
  checkedModelIds.value = [];
}

function toggleChecked(id: string, checked: boolean) {
  if (checked) {
    if (!checkedModelIds.value.includes(id)) checkedModelIds.value.push(id);
    return;
  }
  checkedModelIds.value = checkedModelIds.value.filter((x) => x !== id);
}

function isChecked(id: string): boolean {
  return checkedModelIds.value.includes(id);
}

function confirmPicker() {
  const list = [...localAutoModels.value];
  const seen = new Set(list);
  let appended = 0;
  for (const id of checkedModelIds.value) {
    const name = modelNameByKey.value.get(id);
    if (!name || seen.has(name)) continue;
    seen.add(name);
    list.push(name);
    appended += 1;
  }
  localAutoModels.value = list;
  pickerOpen.value = false;
  checkedModelIds.value = [];
  if (appended > 0) {
    expanded.value = true;
    toast.success(`已添加 ${appended} 个候选模型，点击保存后生效`);
  }
}

async function handleSaveAutoModels() {
  if (!props.adminWriteEnabled || savingAutoModels.value) return;
  savingAutoModels.value = true;
  try {
    await emit('updateAutoModels', localAutoModels.value);
    toast.success('Auto 候选模型优先级排序已保存生效');
  } catch (err: unknown) {
    toast.error(`保存 Auto 模型失败: ${err instanceof Error ? err.message : String(err)}`);
  } finally {
    savingAutoModels.value = false;
  }
}
</script>

<template>
  <div class="space-y-6">
    <!-- 单层毛玻璃卡片：无嵌套多层边框 -->
    <section class="swiss-card overflow-hidden">
      <!-- 顶部标题与操作栏（可点击展开/收起列表） -->
      <div
        class="px-6 py-5 flex flex-wrap items-start justify-between gap-4 cursor-pointer hover:bg-[var(--surface-hover)] transition-colors select-none"
        :class="expanded ? 'border-b border-[var(--border-row)]' : ''"
        data-testid="auto-model-header"
        @click="expanded = !expanded"
      >
        <div class="space-y-1 min-w-0">
          <div class="flex flex-wrap items-center gap-2.5">
            <h2 class="text-[15px] font-semibold text-[var(--text-primary)] tracking-[-0.01em] flex items-center gap-2">
              <Icons name="sliders" size="16" class="text-[var(--accent-primary)]" />
              Auto智能路由
            </h2>
            <span class="text-xs text-[var(--text-muted)] tabular-nums">
              {{ localAutoModels.length }} 项
            </span>
            <span
              v-if="!expanded && localAutoModels.length > 0"
              class="inline-flex items-center gap-1 text-[11px] font-mono px-2 py-0.5 rounded-md bg-[var(--surface-inset)] text-[var(--text-secondary)] border border-[var(--border-subtle)] truncate max-w-[220px]"
            >
              首选 {{ localAutoModels[0] }}
            </span>
            <UiBadge v-if="isDirty" variant="warning" dot class="text-[11px]">
              未保存
            </UiBadge>
          </div>
          <p class="text-xs text-[var(--text-muted)] leading-relaxed">
            调用 <code class="px-1.5 py-0.5 bg-[var(--surface-inset)] rounded text-[var(--text-primary)] font-mono text-[11px]">auto</code> 时按从上到下的顺序逐级选型与故障熔断，支持拖拽排序。
          </p>
        </div>

        <div class="flex items-center gap-2 shrink-0" @click.stop>
          <UiButton
            v-if="adminWriteEnabled"
            variant="outline"
            size="sm"
            data-testid="auto-model-add-open"
            @click="openPicker"
          >
            <Icons name="plus" size="14" />
            添加候选
          </UiButton>
          <UiButton
            variant="default"
            size="sm"
            data-testid="auto-model-save"
            :disabled="!adminWriteEnabled || savingAutoModels"
            @click="handleSaveAutoModels"
          >
            <Icons v-if="savingAutoModels" name="refresh" size="14" class="animate-spin" />
            <Icons v-else name="check" size="14" />
            保存配置
          </UiButton>
          <UiButton
            variant="ghost"
            size="icon"
            data-testid="auto-model-collapse-toggle"
            :aria-expanded="expanded"
            :aria-label="expanded ? '收起 Auto 路由列表' : '展开 Auto 路由列表'"
            class="text-[var(--text-muted)] hover:text-[var(--text-primary)]"
            @click="expanded = !expanded"
          >
            <Icons
              name="chevron-down"
              size="16"
              class="transition-transform duration-[var(--dur-snappy)] ease-[var(--ease-out-expo)]"
              :class="expanded ? 'rotate-0' : '-rotate-90'"
            />
          </UiButton>
        </div>
      </div>

      <!-- 可折叠候选列表区 -->
      <UiCollapsible :open="expanded" data-testid="auto-model-collapsible">
        <div class="p-4 sm:p-5 space-y-2.5">
        <div class="flex items-center justify-between px-1 text-[11px] font-medium text-[var(--text-muted)]">
          <span>Auto路由模型顺序</span>
          <span v-if="canReorder && localAutoModels.length > 1">拖动左侧手柄或点击上下箭头调整优先级</span>
        </div>
        <div
          v-if="localAutoModels.length === 0"
          class="text-center py-10 rounded-xl bg-[var(--surface-inset)] text-[var(--text-muted)] text-xs space-y-2"
        >
          <p>暂无自定义配置，当前使用系统默认顺序（gemini-3.8-flash → deepseek-v4-flash）</p>
        </div>

        <div
          v-else
          class="rounded-xl bg-[var(--surface-inset)] divide-y divide-[var(--border-row)] overflow-hidden"
        >
          <div
            v-for="(model, index) in localAutoModels"
            :key="model"
            class="relative"
          >
            <!-- 顶部拖拽插入指示线 -->
            <div
              v-if="dragOverIndex === index && dragPosition === 'before'"
              data-testid="drag-insertion-indicator"
              data-position="before"
              :data-target-index="index"
              class="absolute -top-px left-2 right-2 z-10 flex items-center pointer-events-none"
            >
              <div class="w-2 h-2 rounded-full bg-[var(--accent-primary)] -ml-1"></div>
              <div class="h-0.5 w-full bg-[var(--accent-primary)] rounded-full"></div>
              <div class="w-2 h-2 rounded-full bg-[var(--accent-primary)] -mr-1"></div>
            </div>

            <div
              data-testid="auto-model-row"
              :data-model="model"
              :data-draggable-disabled="canReorder ? 'false' : 'true'"
              :draggable="canReorder ? 'true' : 'false'"
              class="group flex items-center justify-between gap-3 px-3.5 py-2.5 transition-colors hover:bg-[var(--surface-hover)]"
              :class="[
                canReorder ? 'cursor-grab active:cursor-grabbing' : 'cursor-default opacity-65',
                dragFromIndex === index ? 'opacity-40' : '',
              ]"
              @dragstart="onDragStart(index, $event)"
              @dragover.prevent="onDragOver(index, $event)"
              @drop.prevent="onDrop(index, $event)"
              @dragend="onDragEnd"
            >
              <div class="flex items-center gap-3 min-w-0">
                <span
                  aria-hidden="true"
                  class="text-[var(--text-muted)]/60 group-hover:text-[var(--text-muted)] text-xs leading-none select-none transition-colors"
                >
                  ⋮⋮
                </span>
                <span
                  class="w-5 h-5 rounded-md flex items-center justify-center text-[11px] font-mono font-semibold shrink-0 tabular-nums"
                  :class="
                    index === 0
                      ? 'bg-[var(--brand-50)] text-[var(--accent-primary)]'
                      : 'bg-[var(--surface-l2)] text-[var(--text-muted)]'
                  "
                >
                  {{ index + 1 }}
                </span>
                <span class="font-mono text-[13px] font-medium text-[var(--text-primary)] truncate">
                  {{ model }}
                </span>
                <UiBadge
                  v-if="index === 0"
                  variant="secondary"
                  class="text-[10px] py-0 px-2 text-[var(--accent-primary)] bg-[var(--brand-50)] border-transparent"
                  data-testid="auto-model-top-badge"
                >
                  最高优
                </UiBadge>
              </div>

              <div class="flex items-center gap-0.5 shrink-0">
                <UiButton
                  variant="ghost"
                  size="sm"
                  class="h-7 w-7 p-0 text-[var(--text-muted)] hover:text-[var(--text-primary)]"
                  data-testid="auto-model-up"
                  :disabled="index === 0 || !adminWriteEnabled"
                  title="上移"
                  :aria-label="`上移 ${model}`"
                  @click="moveUp(index)"
                >
                  <span class="text-xs font-medium">↑</span>
                </UiButton>
                <UiButton
                  variant="ghost"
                  size="sm"
                  class="h-7 w-7 p-0 text-[var(--text-muted)] hover:text-[var(--text-primary)]"
                  data-testid="auto-model-down"
                  :disabled="index === localAutoModels.length - 1 || !adminWriteEnabled"
                  title="下移"
                  :aria-label="`下移 ${model}`"
                  @click="moveDown(index)"
                >
                  <span class="text-xs font-medium">↓</span>
                </UiButton>
                <UiButton
                  variant="ghost"
                  size="sm"
                  class="h-7 w-7 p-0 text-[var(--text-muted)] hover:text-[var(--status-danger-fg)] hover:bg-[var(--status-danger-bg)]"
                  :data-testid="`auto-model-remove-${index}`"
                  :disabled="!adminWriteEnabled"
                  title="移除"
                  :aria-label="`移除 ${model}`"
                  @click="removeModel(index)"
                >
                  <Icons name="trash" size="13" />
                </UiButton>
              </div>
            </div>

            <!-- 底部拖拽插入指示线 -->
            <div
              v-if="dragOverIndex === index && dragPosition === 'after'"
              data-testid="drag-insertion-indicator"
              data-position="after"
              :data-target-index="index"
              class="absolute -bottom-px left-2 right-2 z-10 flex items-center pointer-events-none"
            >
              <div class="w-2 h-2 rounded-full bg-[var(--accent-primary)] -ml-1"></div>
              <div class="h-0.5 w-full bg-[var(--accent-primary)] rounded-full"></div>
              <div class="w-2 h-2 rounded-full bg-[var(--accent-primary)] -mr-1"></div>
            </div>
          </div>
        </div>
        </div>
      </UiCollapsible>
    </section>

    <!-- 添加候选弹窗：整行可点击切换 -->
    <UiModal
      :open="pickerOpen"
      max-width="lg"
      testid="auto-model-picker"
      @close="cancelPicker"
    >
      <div class="overflow-hidden">
        <div class="px-5 py-4 border-b border-[var(--border-row)] flex items-center justify-between">
          <h3 class="text-sm font-semibold text-[var(--text-primary)] flex items-center gap-2">
            <Icons name="plus" size="15" class="text-[var(--accent-primary)]" />
            添加候选模型
          </h3>
          <span class="text-xs text-[var(--text-muted)]">按勾选次序追加到末尾</span>
        </div>

        <div class="p-3 max-h-96 overflow-y-auto divide-y divide-[var(--border-row)] custom-scrollbar">
          <label
            v-for="opt in pickerOptions"
            :key="opt.id"
            data-testid="auto-model-option"
            :data-model-id="opt.id"
            class="flex items-center gap-3 px-3 py-2.5 rounded-lg transition-colors hover:bg-[var(--surface-hover)] cursor-pointer select-none"
            :class="isChecked(opt.id) ? 'bg-[var(--surface-inset)]' : ''"
          >
            <input
              type="checkbox"
              class="rounded border-[var(--border-control)] accent-[var(--accent-primary)] focus:ring-0 cursor-pointer shrink-0"
              :checked="isChecked(opt.id)"
              @change="toggleChecked(opt.id, ($event.target as HTMLInputElement).checked)"
            />
            <span class="font-mono text-xs font-medium text-[var(--text-primary)] truncate">{{ opt.name }}</span>
            <span class="text-[11px] text-[var(--text-muted)] shrink-0">{{ opt.provider }}</span>
            <UiBadge v-if="opt.alreadyConfigured" variant="secondary" class="text-[10px] py-0 ml-auto shrink-0">
              已在列表中
            </UiBadge>
          </label>

          <div v-if="pickerOptions.length === 0" class="text-center py-8 text-[var(--text-muted)] text-xs">
            模型目录为空，请先在「服务商与模型」中挂载模型
          </div>
        </div>

        <div class="px-5 py-3.5 bg-[var(--surface-inset)] border-t border-[var(--border-row)] flex items-center justify-between gap-2">
          <span class="text-xs text-[var(--text-muted)] tabular-nums">已选 {{ checkedModelIds.length }} 项</span>
          <div class="flex items-center gap-2">
            <UiButton
              variant="ghost"
              size="sm"
              data-testid="auto-model-picker-cancel"
              @click="cancelPicker"
            >
              取消
            </UiButton>
            <UiButton
              size="sm"
              data-testid="auto-model-picker-confirm"
              @click="confirmPicker"
            >
              确认添加
            </UiButton>
          </div>
        </div>
      </div>
    </UiModal>
  </div>
</template>