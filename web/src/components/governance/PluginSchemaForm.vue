<script setup lang="ts">
import { computed, ref } from 'vue';
import type {
  PluginConfigTier,
  PluginJsonSchema,
  PluginJsonSchemaProperty,
} from '../../types/admin';
import Icons from '../ui/Icons.vue';
import UiCollapsible from '../ui/UiCollapsible.vue';

interface ResolvedSchemaField {
  key: string;
  title: string;
  description: string;
  type: PluginJsonSchemaProperty['type'];
  tier: PluginConfigTier;
  required: boolean;
  secret: boolean;
  defaultValue: unknown;
  enumValues: string[];
  minimum?: number;
  maximum?: number;
}

const FORBIDDEN_KEYS = new Set(['__proto__', 'constructor', 'prototype']);

const props = withDefaults(
  defineProps<{
    schema: PluginJsonSchema | null | undefined;
    modelValue?: Record<string, unknown>;
    readonly?: boolean;
    idPrefix?: string;
  }>(),
  {
    modelValue: () => ({}),
    readonly: false,
    idPrefix: 'plugin-field',
  },
);

const emit = defineEmits<{
  (e: 'update:modelValue', value: Record<string, unknown>): void;
}>();

const coldOpen = ref(false);
/** Local textarea drafts so typing newlines/spaces in controlled v-model is never eaten. */
const arrayDrafts = ref<Record<string, string>>({});

function normalizeTier(raw: unknown): PluginConfigTier {
  if (raw === 'hot' || raw === 'warm' || raw === 'cold') {
    return raw;
  }
  return 'warm';
}

const orderedFields = computed<ResolvedSchemaField[]>(() => {
  const properties = props.schema?.properties;
  if (!properties || typeof properties !== 'object') {
    return [];
  }
  const requiredSet = new Set(Array.isArray(props.schema?.required) ? props.schema.required : []);
  const explicitOrder = Array.isArray(props.schema?.['x-order']) ? props.schema['x-order'] : [];
  const seen = new Set<string>();
  const keys: string[] = [];

  for (const k of explicitOrder) {
    if (
      typeof k === 'string' &&
      !FORBIDDEN_KEYS.has(k) &&
      Object.prototype.hasOwnProperty.call(properties, k) &&
      !seen.has(k)
    ) {
      keys.push(k);
      seen.add(k);
    }
  }
  for (const k of Object.keys(properties)) {
    if (!FORBIDDEN_KEYS.has(k) && !seen.has(k)) {
      keys.push(k);
      seen.add(k);
    }
  }

  return keys.map((key) => {
    const raw = properties[key];
    return {
      key,
      title: raw.title?.trim() || key,
      description: raw.description?.trim() || '',
      type: raw.type || 'string',
      tier: normalizeTier(raw['x-tier']),
      required: requiredSet.has(key),
      secret: raw['x-secret'] === true,
      defaultValue: raw.default,
      enumValues: Array.isArray(raw.enum)
        ? raw.enum.filter((v): v is string => typeof v === 'string')
        : [],
      minimum: typeof raw.minimum === 'number' && Number.isFinite(raw.minimum) ? raw.minimum : undefined,
      maximum: typeof raw.maximum === 'number' && Number.isFinite(raw.maximum) ? raw.maximum : undefined,
    };
  });
});

const hotFields = computed(() => orderedFields.value.filter((f) => f.tier === 'hot'));
const warmFields = computed(() => orderedFields.value.filter((f) => f.tier === 'warm'));
const coldFields = computed(() => orderedFields.value.filter((f) => f.tier === 'cold'));

function currentRawValue(field: ResolvedSchemaField): unknown {
  if (Object.prototype.hasOwnProperty.call(props.modelValue, field.key)) {
    return props.modelValue[field.key];
  }
  return field.defaultValue;
}

function isFieldModifiedFromDefault(field: ResolvedSchemaField): boolean {
  if (!Object.prototype.hasOwnProperty.call(props.modelValue, field.key)) {
    return false;
  }
  const current = props.modelValue[field.key];
  const def = field.defaultValue;
  if (Array.isArray(current) && Array.isArray(def)) {
    return current.length !== def.length || current.some((v, idx) => v !== def[idx]);
  }
  if (def === undefined) {
    if (typeof current === 'string') return current.trim().length > 0;
    if (Array.isArray(current)) return current.length > 0;
    return current !== null && current !== undefined && current !== false;
  }
  return current !== def;
}

const coldModifiedCount = computed(
  () => coldFields.value.filter((f) => isFieldModifiedFromDefault(f)).length,
);

function fieldDomId(key: string): string {
  return `${props.idPrefix}-${key}`;
}

function stringDisplayValue(field: ResolvedSchemaField): string {
  const val = currentRawValue(field);
  if (val === null || val === undefined) return '';
  if (field.secret && !Object.prototype.hasOwnProperty.call(props.modelValue, field.key)) {
    return '';
  }
  return String(val);
}

function arrayDisplayValue(field: ResolvedSchemaField): string {
  if (Object.prototype.hasOwnProperty.call(arrayDrafts.value, field.key)) {
    return arrayDrafts.value[field.key];
  }
  const val = currentRawValue(field);
  if (Array.isArray(val)) {
    return val.map((item) => String(item)).join('\n');
  }
  return '';
}

function booleanDisplayValue(field: ResolvedSchemaField): boolean {
  return Boolean(currentRawValue(field));
}

function updateFieldValue(key: string, nextVal: unknown) {
  if (props.readonly || FORBIDDEN_KEYS.has(key)) return;
  emit('update:modelValue', {
    ...props.modelValue,
    [key]: nextVal,
  });
}

function clearFieldValue(key: string) {
  if (props.readonly || FORBIDDEN_KEYS.has(key)) return;
  const next = { ...props.modelValue };
  delete next[key];
  emit('update:modelValue', next);
}

function onNumberInput(field: ResolvedSchemaField, event: Event) {
  const target = event.target as HTMLInputElement;
  const raw = target.value.trim();
  if (raw === '') {
    clearFieldValue(field.key);
    return;
  }
  const parsed = Number(raw);
  if (!Number.isFinite(parsed)) {
    return;
  }
  if (field.type === 'integer' && !Number.isInteger(parsed)) {
    return;
  }
  updateFieldValue(field.key, parsed);
}

function onArrayInput(field: ResolvedSchemaField, event: Event) {
  const target = event.target as HTMLTextAreaElement;
  arrayDrafts.value = { ...arrayDrafts.value, [field.key]: target.value };
  const items = target.value
    .split('\n')
    .map((line) => line.trim())
    .filter((line) => line.length > 0);
  updateFieldValue(field.key, items);
}

function onArrayBlur(field: ResolvedSchemaField) {
  if (!Object.prototype.hasOwnProperty.call(arrayDrafts.value, field.key)) {
    return;
  }
  const next = { ...arrayDrafts.value };
  delete next[field.key];
  arrayDrafts.value = next;
}

const tierSections = computed(() => {
  const sections: Array<{
    tier: 'hot' | 'warm';
    label: string;
    dotClass: string;
    labelClass: string;
    focusClass: string;
    checkboxClass: string;
    fields: ResolvedSchemaField[];
  }> = [];
  if (hotFields.value.length > 0) {
    sections.push({
      tier: 'hot',
      label: '核心配置 (Hot)',
      dotClass: 'bg-orange-500',
      labelClass: 'text-orange-700',
      focusClass: 'focus:border-orange-400',
      checkboxClass: 'text-orange-600 focus:ring-orange-500',
      fields: hotFields.value,
    });
  }
  if (warmFields.value.length > 0) {
    sections.push({
      tier: 'warm',
      label: '常用配置 (Warm)',
      dotClass: 'bg-teal-500',
      labelClass: 'text-teal-700',
      focusClass: 'focus:border-teal-500',
      checkboxClass: 'text-teal-600 focus:ring-teal-500',
      fields: warmFields.value,
    });
  }
  return sections;
});
</script>

<template>
  <div class="space-y-4" data-testid="plugin-schema-form">
    <div
      v-if="orderedFields.length === 0"
      class="text-xs text-slate-400 italic py-2"
      data-testid="schema-empty"
    >
      此插件无需额外配置参数。
    </div>

    <!-- L1 Hot & L2 Warm Tiers -->
    <div
      v-for="section in tierSections"
      :key="section.tier"
      class="space-y-3"
      :data-testid="`schema-tier-${section.tier}`"
    >
      <div
        class="flex items-center gap-1.5 text-[11px] font-semibold uppercase tracking-wider"
        :class="section.labelClass"
      >
        <span class="w-1.5 h-1.5 rounded-full" :class="section.dotClass" />
        {{ section.label }}
      </div>

      <div class="grid grid-cols-1 md:grid-cols-2 gap-3">
        <div
          v-for="field in section.fields"
          :key="field.key"
          class="space-y-1"
          :data-testid="`schema-field-${field.key}`"
        >
          <div
            v-if="field.type === 'boolean'"
            class="flex items-center gap-1 text-xs font-medium text-slate-700"
          >
            <span>{{ field.title }}</span>
            <span v-if="field.required" class="text-orange-600" aria-hidden="true">*</span>
          </div>
          <label
            v-else
            :for="fieldDomId(field.key)"
            class="flex items-center gap-1 text-xs font-medium text-slate-700"
          >
            <span>{{ field.title }}</span>
            <span v-if="field.required" class="text-orange-600" aria-hidden="true">*</span>
          </label>

          <select
            v-if="field.enumValues.length > 0"
            :id="fieldDomId(field.key)"
            :value="stringDisplayValue(field)"
            :disabled="readonly"
            class="w-full px-2.5 py-1.5 text-xs bg-white/80 border border-slate-200 rounded-lg text-slate-800 focus:outline-none disabled:bg-slate-50/70 disabled:text-slate-500"
            :class="section.focusClass"
            @change="updateFieldValue(field.key, ($event.target as HTMLSelectElement).value)"
          >
            <option
              v-if="!field.enumValues.includes(stringDisplayValue(field))"
              value=""
              disabled
            >
              请选择…
            </option>
            <option v-for="opt in field.enumValues" :key="opt" :value="opt">{{ opt }}</option>
          </select>

          <label
            v-else-if="field.type === 'boolean'"
            :for="fieldDomId(field.key)"
            class="inline-flex items-center gap-2 text-xs text-slate-700 pt-1 cursor-pointer"
          >
            <input
              :id="fieldDomId(field.key)"
              type="checkbox"
              :checked="booleanDisplayValue(field)"
              :disabled="readonly"
              class="rounded border-slate-300"
              :class="section.checkboxClass"
              @change="updateFieldValue(field.key, ($event.target as HTMLInputElement).checked)"
            />
            <span>{{ booleanDisplayValue(field) ? '已开启' : '已关闭' }}</span>
          </label>

          <textarea
            v-else-if="field.type === 'array'"
            :id="fieldDomId(field.key)"
            :value="arrayDisplayValue(field)"
            :disabled="readonly"
            rows="2"
            placeholder="每行一项"
            class="w-full px-2.5 py-1.5 text-xs font-mono bg-white/80 border border-slate-200 rounded-lg text-slate-800 focus:outline-none disabled:bg-slate-50/70 disabled:text-slate-500"
            :class="section.focusClass"
            @input="onArrayInput(field, $event)"
            @blur="onArrayBlur(field)"
          />

          <input
            v-else-if="field.type === 'integer' || field.type === 'number'"
            :id="fieldDomId(field.key)"
            type="number"
            :value="stringDisplayValue(field)"
            :min="field.minimum"
            :max="field.maximum"
            :step="field.type === 'integer' ? '1' : 'any'"
            :disabled="readonly"
            class="w-full px-2.5 py-1.5 text-xs font-mono bg-white/80 border border-slate-200 rounded-lg text-slate-800 focus:outline-none disabled:bg-slate-50/70 disabled:text-slate-500"
            :class="section.focusClass"
            @input="onNumberInput(field, $event)"
          />

          <input
            v-else
            :id="fieldDomId(field.key)"
            :type="field.secret ? 'password' : 'text'"
            :autocomplete="field.secret ? 'off' : undefined"
            :value="stringDisplayValue(field)"
            :disabled="readonly"
            :placeholder="field.secret ? '••••••••' : ''"
            class="w-full px-2.5 py-1.5 text-xs bg-white/80 border border-slate-200 rounded-lg text-slate-800 focus:outline-none disabled:bg-slate-50/70 disabled:text-slate-500"
            :class="section.focusClass"
            @input="updateFieldValue(field.key, ($event.target as HTMLInputElement).value)"
          />

          <p v-if="field.description" class="text-[11px] text-slate-500 leading-relaxed">
            {{ field.description }}
          </p>
        </div>
      </div>
    </div>

    <!-- L3 Cold Tier: 专家/低频配置默认折叠（严禁抽屉） -->
    <div v-if="coldFields.length > 0" class="pt-1 border-t border-slate-200/60" data-testid="schema-tier-cold">
      <button
        type="button"
        class="inline-flex items-center gap-1.5 text-xs font-medium text-slate-600 hover:text-slate-900 py-1 cursor-pointer"
        :aria-expanded="coldOpen"
        data-testid="schema-cold-toggle"
        @click="coldOpen = !coldOpen"
      >
        <Icons :name="coldOpen ? 'chevron-down' : 'chevron-right'" size="14" />
        <span>专家配置 (Cold · {{ coldFields.length }} 项)</span>
        <span
          v-if="coldModifiedCount > 0"
          class="inline-flex items-center gap-1 px-1.5 py-0.5 rounded-full bg-orange-50 text-orange-700 text-[10px] font-semibold"
          data-testid="schema-cold-modified-dot"
        >
          <span class="w-1.5 h-1.5 rounded-full bg-orange-500" />
          {{ coldModifiedCount }} 已自定义
        </span>
      </button>

      <UiCollapsible :open="coldOpen">
        <div class="grid grid-cols-1 md:grid-cols-2 gap-3 pt-2.5">
          <div
            v-for="field in coldFields"
            :key="field.key"
            class="space-y-1"
            :data-testid="`schema-field-${field.key}`"
          >
            <div
              v-if="field.type === 'boolean'"
              class="flex items-center gap-1 text-xs font-medium text-slate-700"
            >
              <span>{{ field.title }}</span>
              <span v-if="field.required" class="text-orange-600" aria-hidden="true">*</span>
            </div>
            <label
              v-else
              :for="fieldDomId(field.key)"
              class="flex items-center gap-1 text-xs font-medium text-slate-700"
            >
              <span>{{ field.title }}</span>
              <span v-if="field.required" class="text-orange-600" aria-hidden="true">*</span>
            </label>

            <select
              v-if="field.enumValues.length > 0"
              :id="fieldDomId(field.key)"
              :value="stringDisplayValue(field)"
              :disabled="readonly"
              class="w-full px-2.5 py-1.5 text-xs bg-white/80 border border-slate-200 rounded-lg text-slate-800 focus:outline-none focus:border-orange-400 disabled:bg-slate-50/70 disabled:text-slate-500"
              @change="updateFieldValue(field.key, ($event.target as HTMLSelectElement).value)"
            >
              <option
                v-if="!field.enumValues.includes(stringDisplayValue(field))"
                value=""
                disabled
              >
                请选择…
              </option>
              <option v-for="opt in field.enumValues" :key="opt" :value="opt">{{ opt }}</option>
            </select>

            <label
              v-else-if="field.type === 'boolean'"
              :for="fieldDomId(field.key)"
              class="inline-flex items-center gap-2 text-xs text-slate-700 pt-1 cursor-pointer"
            >
              <input
                :id="fieldDomId(field.key)"
                type="checkbox"
                :checked="booleanDisplayValue(field)"
                :disabled="readonly"
                class="rounded border-slate-300 text-orange-600 focus:ring-orange-500"
                @change="updateFieldValue(field.key, ($event.target as HTMLInputElement).checked)"
              />
              <span>{{ booleanDisplayValue(field) ? '已开启' : '已关闭' }}</span>
            </label>

            <textarea
              v-else-if="field.type === 'array'"
              :id="fieldDomId(field.key)"
              :value="arrayDisplayValue(field)"
              :disabled="readonly"
              rows="2"
              placeholder="每行一项"
              class="w-full px-2.5 py-1.5 text-xs font-mono bg-white/80 border border-slate-200 rounded-lg text-slate-800 focus:outline-none focus:border-orange-400 disabled:bg-slate-50/70 disabled:text-slate-500"
              @input="onArrayInput(field, $event)"
              @blur="onArrayBlur(field)"
            />

            <input
              v-else-if="field.type === 'integer' || field.type === 'number'"
              :id="fieldDomId(field.key)"
              type="number"
              :value="stringDisplayValue(field)"
              :min="field.minimum"
              :max="field.maximum"
              :step="field.type === 'integer' ? '1' : 'any'"
              :disabled="readonly"
              class="w-full px-2.5 py-1.5 text-xs font-mono bg-white/80 border border-slate-200 rounded-lg text-slate-800 focus:outline-none focus:border-orange-400 disabled:bg-slate-50/70 disabled:text-slate-500"
              @input="onNumberInput(field, $event)"
            />

            <input
              v-else
              :id="fieldDomId(field.key)"
              :type="field.secret ? 'password' : 'text'"
              :autocomplete="field.secret ? 'off' : undefined"
              :value="stringDisplayValue(field)"
              :disabled="readonly"
              :placeholder="field.secret ? '••••••••' : ''"
              class="w-full px-2.5 py-1.5 text-xs bg-white/80 border border-slate-200 rounded-lg text-slate-800 focus:outline-none focus:border-orange-400 disabled:bg-slate-50/70 disabled:text-slate-500"
              @input="updateFieldValue(field.key, ($event.target as HTMLInputElement).value)"
            />

            <p v-if="field.description" class="text-[11px] text-slate-500 leading-relaxed">
              {{ field.description }}
            </p>
          </div>
        </div>
      </UiCollapsible>
    </div>
  </div>
</template>
