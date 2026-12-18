// @vitest-environment happy-dom
import { describe, expect, it, vi } from 'vitest';
import { createApp, defineComponent, h, nextTick, ref } from 'vue';
import PluginSchemaForm from './PluginSchemaForm.vue';
import type { PluginJsonSchema } from '../../types/admin';

const SAMPLE_SCHEMA: PluginJsonSchema = {
  type: 'object',
  'x-order': ['api_key', 'base_url', 'region', 'strict_tls', 'egress_pool', 'timeout_ms'],
  required: ['api_key', 'base_url'],
  properties: {
    base_url: {
      type: 'string',
      title: '上游地址',
      description: 'API 入口 URL',
      'x-tier': 'hot',
    },
    api_key: {
      type: 'string',
      title: '访问令牌',
      'x-tier': 'hot',
      'x-secret': true,
    },
    region: {
      type: 'string',
      title: '区域',
      'x-tier': 'warm',
      enum: ['us-east', 'eu-west', 'ap-east'],
      default: 'us-east',
    },
    strict_tls: {
      type: 'boolean',
      title: '严格 TLS',
      'x-tier': 'cold',
      default: true,
    },
    egress_pool: {
      type: 'array',
      title: '出口池',
      'x-tier': 'cold',
      items: { type: 'string' },
    },
    timeout_ms: {
      type: 'integer',
      title: '超时毫秒',
      'x-tier': 'cold',
      default: 15000,
      minimum: 1000,
      maximum: 120000,
    },
  },
};

function mountForm(props: Record<string, unknown>) {
  const container = document.createElement('div');
  document.body.appendChild(container);
  const app = createApp(PluginSchemaForm, props);
  app.mount(container);
  return {
    container,
    unmount() {
      app.unmount();
      container.remove();
    },
  };
}

describe('PluginSchemaForm (Stage 4 hotspot-tiered dynamic form)', () => {
  it('groups fields by x-tier and preserves x-order within each tier', async () => {
    const { container, unmount } = mountForm({
      schema: SAMPLE_SCHEMA,
      modelValue: {},
    });
    await nextTick();

    const hotSection = container.querySelector('[data-testid="schema-tier-hot"]');
    const warmSection = container.querySelector('[data-testid="schema-tier-warm"]');
    const coldSection = container.querySelector('[data-testid="schema-tier-cold"]');
    expect(hotSection).not.toBeNull();
    expect(warmSection).not.toBeNull();
    expect(coldSection).not.toBeNull();

    // Hot fields follow x-order: api_key before base_url
    const hotFieldIds = Array.from(
      hotSection!.querySelectorAll('[data-testid^="schema-field-"]'),
    ).map((el) => el.getAttribute('data-testid'));
    expect(hotFieldIds).toEqual(['schema-field-api_key', 'schema-field-base_url']);

    // Secret field uses password input with autocomplete="off"
    const secretInput = container.querySelector(
      '[data-testid="schema-field-api_key"] input',
    ) as HTMLInputElement;
    expect(secretInput.type).toBe('password');
    expect(secretInput.getAttribute('autocomplete')).toBe('off');

    // Cold section starts collapsed (aria-expanded="false") with no modified dot
    const coldToggle = container.querySelector('[data-testid="schema-cold-toggle"]') as HTMLButtonElement;
    expect(coldToggle.getAttribute('aria-expanded')).toBe('false');
    expect(container.querySelector('[data-testid="schema-cold-modified-dot"]')).toBeNull();

    // Boolean field has exactly one <label> for its checkbox (no duplicate labels)
    const boolLabels = container.querySelectorAll('[data-testid="schema-field-strict_tls"] label');
    expect(boolLabels.length).toBe(1);

    unmount();
  });

  it('supports stateful two-way v-model for array newlines, numeric clear, and strict integer parsing', async () => {
    const state = ref<Record<string, unknown>>({ timeout_ms: 30000 });
    const Wrapper = defineComponent({
      setup() {
        return () =>
          h(PluginSchemaForm, {
            schema: SAMPLE_SCHEMA,
            modelValue: state.value,
            'onUpdate:modelValue': (next: Record<string, unknown>) => {
              state.value = next;
            },
          });
      },
    });
    const container = document.createElement('div');
    document.body.appendChild(container);
    const app = createApp(Wrapper);
    app.mount(container);
    await nextTick();

    // Initially 1 Cold field modified
    expect(container.querySelector('[data-testid="schema-cold-modified-dot"]')?.textContent).toContain(
      '1 已自定义',
    );

    // Expand Cold section
    (container.querySelector('[data-testid="schema-cold-toggle"]') as HTMLButtonElement).click();
    await nextTick();

    // Typing trailing newline in controlled array textarea must NOT be eaten while focused
    const poolTextarea = container.querySelector(
      '[data-testid="schema-field-egress_pool"] textarea',
    ) as HTMLTextAreaElement;
    poolTextarea.value = 'http://127.0.0.1:8080\n';
    poolTextarea.dispatchEvent(new Event('input'));
    await nextTick();
    expect(poolTextarea.value).toBe('http://127.0.0.1:8080\n');
    expect(state.value.egress_pool).toEqual(['http://127.0.0.1:8080']);

    // Blur snaps textarea to normalized lines
    poolTextarea.dispatchEvent(new Event('blur'));
    await nextTick();
    expect(poolTextarea.value).toBe('http://127.0.0.1:8080');

    // Fractional value rejected for integer field
    const timeoutInput = container.querySelector(
      '[data-testid="schema-field-timeout_ms"] input',
    ) as HTMLInputElement;
    timeoutInput.value = '12.9';
    timeoutInput.dispatchEvent(new Event('input'));
    await nextTick();
    expect(state.value.timeout_ms).toBe(30000);

    // Clearing numeric field deletes the key from modelValue (not undefined) and falls back to default
    timeoutInput.value = '';
    timeoutInput.dispatchEvent(new Event('input'));
    await nextTick();
    expect(Object.prototype.hasOwnProperty.call(state.value, 'timeout_ms')).toBe(false);

    app.unmount();
    container.remove();
  });

  it('filters prototype-pollution keys and renders disabled placeholder for unset enum', async () => {
    const onUpdate = vi.fn();
    const hostileSchema: PluginJsonSchema = {
      type: 'object',
      'x-order': ['__proto__', 'constructor', 'prototype', 'mode'],
      properties: {
        ['constructor']: { type: 'string' as const, title: 'Bad', 'x-tier': 'hot' as const },
        prototype: { type: 'string', title: 'Bad2', 'x-tier': 'hot' },
        mode: { type: 'string', title: 'Mode', 'x-tier': 'hot', enum: ['fast', 'safe'] },
      },
    };
    const { container, unmount } = mountForm({
      schema: hostileSchema,
      modelValue: {},
      'onUpdate:modelValue': onUpdate,
    });
    await nextTick();

    expect(container.querySelector('[data-testid="schema-field-constructor"]')).toBeNull();
    expect(container.querySelector('[data-testid="schema-field-prototype"]')).toBeNull();
    const select = container.querySelector('[data-testid="schema-field-mode"] select') as HTMLSelectElement;
    const disabledPlaceholder = select.querySelector('option[value=""][disabled]');
    expect(disabledPlaceholder).not.toBeNull();

    unmount();
  });

  it('renders empty state cleanly when schema has no properties', async () => {
    const { container, unmount } = mountForm({
      schema: { type: 'object', properties: {} },
    });
    await nextTick();
    expect(container.querySelector('[data-testid="schema-empty"]')).not.toBeNull();
    unmount();
  });
});
