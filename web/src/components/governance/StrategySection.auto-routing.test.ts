// @vitest-environment happy-dom
import { describe, it, expect, afterEach, vi } from 'vitest';
import { createApp, nextTick, defineComponent, h } from 'vue';
import StrategySection from './StrategySection.vue';

/**
 * wave-2 acceptance contract for the Auto intelligent-routing card.
 *
 * Auto routing took over global dispatch, so the global strategy picker
 * (Economy / Speed / Reliable / Balanced) is gone. What remains is a single
 * Auto card that owns:
 *   - the `Auto智能路由` heading,
 *   - an `Auto路由模型顺序` candidate list (drag + keyboard reorderable),
 *   - a checkbox dialog over the FULL model catalogue to append candidates —
 *     no text input, no search box,
 *   - the existing save / highest-priority badge / remove affordances.
 *
 * Every case below is falsifiable against the pre-change UI: the old build
 * still renders four `strategy-card` tiles, an `Auto 智能路由优先级与高可用候选`
 * heading, a `当前网关实时动态首选执行链路` block and a free-text add input.
 */

type AnyProps = Record<string, unknown>;

const ALL_MODELS: Array<{ provider: string; name: string }> = [
  { provider: 'antigravity', name: 'gemini-3.8-flash' },
  { provider: 'deepseek', name: 'deepseek-v4-flash' },
  { provider: 'openai', name: 'gpt-4o' },
  { provider: 'openai', name: 'gpt-4o-mini' },
];

const AUTO_MODELS = ['gemini-3.8-flash', 'deepseek-v4-flash'];

function mountSection(props: AnyProps, listeners: AnyProps = {}) {
  const container = document.createElement('div');
  document.body.appendChild(container);
  const Host = defineComponent({
    render: () => h(StrategySection as any, { ...props, ...listeners }),
  });
  const app = createApp(Host);
  app.mount(container);
  return { app, container };
}

function q(container: HTMLElement | null | undefined, testid: string): HTMLElement | null {
  return container ? container.querySelector<HTMLElement>(`[data-testid="${testid}"]`) : null;
}

function qa(container: HTMLElement | null | undefined, selector: string): HTMLElement[] {
  return container ? Array.from(container.querySelectorAll<HTMLElement>(selector)) : [];
}

function text(container: HTMLElement): string {
  return container.textContent || '';
}

async function flush(times = 2): Promise<void> {
  for (let i = 0; i < times; i += 1) {
    await nextTick();
  }
}

/** Click that fails loudly (and legibly) when the contract element is absent. */
function click(el: HTMLElement | null, what: string): void {
  expect(el, `expected [data-testid] for ${what} to exist`).not.toBeNull();
  el!.click();
}

function need<T>(value: T | null | undefined, what: string): T {
  expect(value ?? null, `expected ${what} to exist`).not.toBeNull();
  return value as T;
}

/** HTML5 drag sequence: source row dragged onto the target row with position ('before' | 'after'). */
function dragOnto(
  source: HTMLElement,
  target: HTMLElement,
  position: 'before' | 'after' = 'before',
): void {
  const dt = new Event('dragstart') as Event & { dataTransfer?: DataTransfer };
  const over = new Event('dragover', { bubbles: true, cancelable: true }) as Event & {
    dataTransfer?: DataTransfer;
    clientY?: number;
  };
  // Mock bounding rect if not present or zero
  const rect = target.getBoundingClientRect();
  const top = rect.top || 100;
  const height = rect.height || 40;
  // If 'before', clientY is in the upper half; if 'after', in the lower half
  over.clientY = position === 'before' ? top + height * 0.25 : top + height * 0.75;

  const drop = new Event('drop', { bubbles: true, cancelable: true }) as Event & {
    dataTransfer?: DataTransfer;
    clientY?: number;
  };
  drop.clientY = over.clientY;

  const end = new Event('dragend', { bubbles: true });
  source.dispatchEvent(dt);
  target.dispatchEvent(over);
  target.dispatchEvent(drop);
  source.dispatchEvent(end);
}

function dispatchDrag(el: HTMLElement, type: string): void {
  el.dispatchEvent(new Event(type, { bubbles: true }));
}

describe('StrategySection — wave-2 Auto 智能路由', () => {
  afterEach(() => {
    document.body.innerHTML = '';
    vi.restoreAllMocks();
  });

  it('renames the card to Auto智能路由 and drops the global strategy picker', async () => {
    const { app, container } = mountSection({
      adminWriteEnabled: true,
      autoModels: AUTO_MODELS,
      allModels: ALL_MODELS,
    });
    await flush();

    const body = text(container);
    expect(body).toContain('Auto智能路由');
    // The retired global strategy surface must be entirely absent.
    expect(body).not.toContain('全局分流调度策略');
    expect(body).not.toContain('Economy 经济优先');
    expect(body).not.toContain('Speed 速度优先');
    expect(body).not.toContain('Reliable 稳定优先');
    expect(body).not.toContain('Balanced 综合均衡');
    expect(qa(container, '[data-testid="strategy-card"]')).toHaveLength(0);
    // The retired live-resolution mirror block is gone as well.
    expect(body).not.toContain('当前网关实时动态首选执行链路');
    app.unmount();
  });

  it('relabels the candidate list to Auto路由模型顺序', async () => {
    const { app, container } = mountSection({
      adminWriteEnabled: true,
      autoModels: AUTO_MODELS,
      allModels: ALL_MODELS,
    });
    await flush();

    expect(text(container)).toContain('Auto路由模型顺序');
    expect(text(container)).not.toContain('自定义优先配置序列表');
    // Regression red line: the candidates themselves still render in order.
    const rows = qa(container, '[data-testid="auto-model-row"]');
    expect(rows).toHaveLength(2);
    expect(rows[0].textContent).toContain('gemini-3.8-flash');
    expect(rows[1].textContent).toContain('deepseek-v4-flash');
    // Highest-priority badge survives on the first row only.
    expect(qa(container, '[data-testid="auto-model-top-badge"]')).toHaveLength(1);
    app.unmount();
  });

  it('replaces the free-text add input with a checkbox dialog over all models', async () => {
    const { app, container } = mountSection({
      adminWriteEnabled: true,
      autoModels: AUTO_MODELS,
      allModels: ALL_MODELS,
    });
    await flush();

    // Before opening: no input, no dialog.
    expect(container.querySelectorAll('input[type="text"]')).toHaveLength(0);
    expect(q(document.body, 'auto-model-picker')).toBeNull();
    expect(text(container)).not.toContain('输入主力模型名称');

    click(q(container, 'auto-model-add-open'), 'auto-model-add-open');
    await flush();

    const dialog = q(document.body, 'auto-model-picker');
    expect(dialog).not.toBeNull();
    // No text input and no search box inside the dialog.
    expect(dialog!.querySelectorAll('input')).toHaveLength(ALL_MODELS.length);
    expect(qa(dialog!, 'input').every((i) => i.getAttribute('type') === 'checkbox')).toBe(true);
    expect(dialog!.querySelectorAll('input[type="search"], input[type="text"]')).toHaveLength(0);

    // Every catalogue model is offered, including the ones already configured.
    const optionIds = qa(dialog!, '[data-testid="auto-model-option"]').map((el) =>
      el.getAttribute('data-model-id'),
    );
    expect(optionIds).toEqual([
      'antigravity/gemini-3.8-flash',
      'deepseek/deepseek-v4-flash',
      'openai/gpt-4o',
      'openai/gpt-4o-mini',
    ]);
    app.unmount();
  });

  it('appends checked candidates in check order, skipping duplicates, and never auto-saves', async () => {
    const onUpdateAutoModels = vi.fn();
    const { app, container } = mountSection(
      { adminWriteEnabled: true, autoModels: AUTO_MODELS, allModels: ALL_MODELS },
      { onUpdateAutoModels },
    );
    await flush();

    click(q(container, 'auto-model-add-open'), 'auto-model-add-open');
    await flush();

    const dialog = need(q(document.body, 'auto-model-picker'), 'auto-model-picker');
    const boxes = qa(dialog, '[data-testid="auto-model-option"] input');
    // Check gpt-4o-mini FIRST, then gpt-4o, then an already-present model.
    (boxes[3] as HTMLInputElement).click();
    await flush();
    (boxes[2] as HTMLInputElement).click();
    await flush();
    (boxes[0] as HTMLInputElement).click();
    await flush();

    click(q(document.body, 'auto-model-picker-confirm'), 'auto-model-picker-confirm');
    await flush();

    const rows = qa(container, '[data-testid="auto-model-row"]');
    expect(rows.map((r) => r.getAttribute('data-model'))).toEqual([
      'gemini-3.8-flash',
      'deepseek-v4-flash',
      'gpt-4o-mini',
      'gpt-4o',
    ]);
    // Check order, not catalogue order — and the save is still an explicit act.
    expect(onUpdateAutoModels).not.toHaveBeenCalled();
    app.unmount();
  });

  it('cancel discards the pending selection and resets checkboxes on reopen', async () => {
    const onUpdateAutoModels = vi.fn();
    const { app, container } = mountSection(
      { adminWriteEnabled: true, autoModels: AUTO_MODELS, allModels: ALL_MODELS },
      { onUpdateAutoModels },
    );
    await flush();

    click(q(container, 'auto-model-add-open'), 'auto-model-add-open');
    await flush();
    const firstOpen = qa(need(q(document.body, 'auto-model-picker'), 'auto-model-picker'), '[data-testid="auto-model-option"] input');
    (firstOpen[2] as HTMLInputElement).click();
    await flush();
    click(q(document.body, 'auto-model-picker-cancel'), 'auto-model-picker-cancel');
    await flush();

    expect(q(document.body, 'auto-model-picker')).toBeNull();
    expect(qa(container, '[data-testid="auto-model-row"]')).toHaveLength(2);
    expect(onUpdateAutoModels).not.toHaveBeenCalled();

    // Reopening starts from a clean slate — no stale check marks.
    click(q(container, 'auto-model-add-open'), 'auto-model-add-open');
    await flush();
    const secondOpen = qa(need(q(document.body, 'auto-model-picker'), 'auto-model-picker'), '[data-testid="auto-model-option"] input');
    expect(secondOpen.every((i) => (i as HTMLInputElement).checked === false)).toBe(true);
    app.unmount();
  });

  it('drag-reorders the candidate list and the save event carries the new order', async () => {
    const onUpdateAutoModels = vi.fn();
    const { app, container } = mountSection(
      { adminWriteEnabled: true, autoModels: AUTO_MODELS, allModels: ALL_MODELS },
      { onUpdateAutoModels },
    );
    await flush();

    let rows = qa(container, '[data-testid="auto-model-row"]');
    expect(rows.length, 'Auto candidate rows must render').toBe(2);
    expect(rows.map((r) => r.getAttribute('data-model'))).toEqual([
      'gemini-3.8-flash',
      'deepseek-v4-flash',
    ]);
    expect(rows[0].getAttribute('draggable')).toBe('true');

    dragOnto(rows[1], rows[0]);
    await flush();

    rows = qa(container, '[data-testid="auto-model-row"]');
    expect(rows.map((r) => r.getAttribute('data-model'))).toEqual([
      'deepseek-v4-flash',
      'gemini-3.8-flash',
    ]);
    // Reordering alone must not persist anything.
    expect(onUpdateAutoModels).not.toHaveBeenCalled();

    click(q(container, 'auto-model-save'), 'auto-model-save');
    await flush();
    expect(onUpdateAutoModels).toHaveBeenCalledTimes(1);
    expect(onUpdateAutoModels.mock.calls[0][0]).toEqual([
      'deepseek-v4-flash',
      'gemini-3.8-flash',
    ]);
    app.unmount();
  });

  it('keeps keyboard/button reorder as the accessible alternative to dragging', async () => {
    const { app, container } = mountSection({
      adminWriteEnabled: true,
      autoModels: AUTO_MODELS,
      allModels: ALL_MODELS,
    });
    await flush();

    let rows = qa(container, '[data-testid="auto-model-row"]');
    expect(rows.length, 'Auto candidate rows must render').toBe(2);
    // First row cannot move up; second row can move up.
    expect((need(q(rows[0], 'auto-model-up'), 'auto-model-up on the first row') as HTMLButtonElement).disabled).toBe(true);
    expect((need(q(rows[1], 'auto-model-up'), 'auto-model-up on the last row') as HTMLButtonElement).disabled).toBe(false);
    expect((need(q(rows[0], 'auto-model-down'), 'auto-model-down on the first row') as HTMLButtonElement).disabled).toBe(false);
    expect((need(q(rows[1], 'auto-model-down'), 'auto-model-down on the last row') as HTMLButtonElement).disabled).toBe(true);

    click(q(rows[1], 'auto-model-up'), 'auto-model-up on the last row');
    await flush();
    rows = qa(container, '[data-testid="auto-model-row"]');
    expect(rows.map((r) => r.getAttribute('data-model'))).toEqual([
      'deepseek-v4-flash',
      'gemini-3.8-flash',
    ]);
    app.unmount();
  });

  it('freezes every write affordance (drag, add, save, remove, move) when admin writes are closed', async () => {
    const onUpdateAutoModels = vi.fn();
    const { app, container } = mountSection(
      { adminWriteEnabled: false, autoModels: AUTO_MODELS, allModels: ALL_MODELS },
      { onUpdateAutoModels },
    );
    await flush();

    const rows = qa(container, '[data-testid="auto-model-row"]');
    expect(rows.length, 'Auto candidate rows must render').toBe(2);
    for (const row of rows) {
      expect(row.getAttribute('draggable')).toBe('false');
      expect(row.getAttribute('data-draggable-disabled')).toBe('true');
    }
    expect((need(q(container, 'auto-model-save'), 'auto-model-save') as HTMLButtonElement).disabled).toBe(true);
    for (const id of ['auto-model-up', 'auto-model-down', 'auto-model-remove']) {
      for (const el of qa(container, `[data-testid="${id}"]`)) {
        expect((el as HTMLButtonElement).disabled).toBe(true);
      }
    }
    // The picker trigger is not rendered at all on a read-only console.
    expect(q(container, 'auto-model-add-open')).toBeNull();

    // And a synthetic drag cannot reorder anything.
    dragOnto(rows[1], rows[0]);
    await flush();
    expect(
      qa(container, '[data-testid="auto-model-row"]').map((r) => r.getAttribute('data-model')),
    ).toEqual(['gemini-3.8-flash', 'deepseek-v4-flash']);
    expect(onUpdateAutoModels).not.toHaveBeenCalled();
    app.unmount();
  });

  it('keeps the empty state and the remove affordance intact', async () => {
    const onUpdateAutoModels = vi.fn();
    const { app, container } = mountSection(
      { adminWriteEnabled: true, autoModels: [], allModels: ALL_MODELS },
      { onUpdateAutoModels },
    );
    await flush();

    expect(text(container)).toContain('暂无自定义配置');
    expect(qa(container, '[data-testid="auto-model-row"]')).toHaveLength(0);

    // Remove works on a populated list.
    app.unmount();
    const second = mountSection(
      { adminWriteEnabled: true, autoModels: AUTO_MODELS, allModels: ALL_MODELS },
      { onUpdateAutoModels },
    );
    await flush();
    click(q(second.container, 'auto-model-remove-1'), 'auto-model-remove-1');
    await flush();
    expect(
      qa(second.container, '[data-testid="auto-model-row"]').map((r) => r.getAttribute('data-model')),
    ).toEqual(['gemini-3.8-flash']);
    expect(onUpdateAutoModels).not.toHaveBeenCalled();
    second.app.unmount();
  });

  it('ignores a dragstart that the browser starts outside a row', async () => {
    const { app, container } = mountSection({
      adminWriteEnabled: true,
      autoModels: AUTO_MODELS,
      allModels: ALL_MODELS,
    });
    await flush();

    dispatchDrag(container, 'dragstart');
    dispatchDrag(need(qa(container, '[data-testid="auto-model-row"]')[1], 'second Auto row'), 'drop');
    await flush();

    expect(
      qa(container, '[data-testid="auto-model-row"]').map((r) => r.getAttribute('data-model')),
    ).toEqual(['gemini-3.8-flash', 'deepseek-v4-flash']);
    app.unmount();
  });

  it('renders precision cursor line indicator when dragging over top or bottom half of a row', async () => {
    const { app, container } = mountSection({
      adminWriteEnabled: true,
      autoModels: ['model-a', 'model-b', 'model-c'],
      allModels: ALL_MODELS,
    });
    await flush();

    const rows = qa(container, '[data-testid="auto-model-row"]');
    // Start drag from first row
    rows[0].dispatchEvent(new Event('dragstart', { bubbles: true }));

    // Mock getBoundingClientRect on target row
    rows[1].getBoundingClientRect = () => ({
      top: 100,
      bottom: 140,
      height: 40,
      left: 0,
      right: 200,
      width: 200,
      x: 0,
      y: 100,
      toJSON: () => {},
    });

    // Drag over top half (before)
    const overBefore = new MouseEvent('dragover', { bubbles: true, cancelable: true, clientY: 110 });
    rows[1].dispatchEvent(overBefore);
    await flush();

    // Must NOT have the whole-box activation outline
    expect(rows[1].className).not.toContain('ring-2 ring-indigo-400');
    // Must render insertion indicator line
    const indicatorTop = container.querySelector('[data-testid="drag-insertion-indicator"]');
    expect(indicatorTop, 'must render cursor indicator line').not.toBeNull();
    expect(indicatorTop?.getAttribute('data-position')).toBe('before');
    expect(indicatorTop?.getAttribute('data-target-index')).toBe('1');

    // Drag over bottom half (after)
    const overAfter = new MouseEvent('dragover', { bubbles: true, cancelable: true, clientY: 130 });
    rows[1].dispatchEvent(overAfter);
    await flush();

    const indicatorBottom = container.querySelector('[data-testid="drag-insertion-indicator"]');
    expect(indicatorBottom, 'must render cursor indicator line').not.toBeNull();
    expect(indicatorBottom?.getAttribute('data-position')).toBe('after');
    expect(indicatorBottom?.getAttribute('data-target-index')).toBe('1');

    // Dragend clears the indicator
    rows[0].dispatchEvent(new Event('dragend', { bubbles: true }));
    await flush();
    expect(container.querySelector('[data-testid="drag-insertion-indicator"]')).toBeNull();

    app.unmount();
  });

  it('supports precise insertion before or after a specific model item', async () => {
    const onUpdateAutoModels = vi.fn();
    const { app, container } = mountSection(
      {
        adminWriteEnabled: true,
        autoModels: ['model-a', 'model-b', 'model-c', 'model-d'],
        allModels: ALL_MODELS,
      },
      { onUpdateAutoModels },
    );
    await flush();

    let rows = qa(container, '[data-testid="auto-model-row"]');
    // Setup boundingClientRect mocks for rows
    rows.forEach((r, idx) => {
      r.getBoundingClientRect = () => ({
        top: 100 + idx * 40,
        bottom: 140 + idx * 40,
        height: 40,
        left: 0,
        right: 200,
        width: 200,
        x: 0,
        y: 100 + idx * 40,
        toJSON: () => {},
      });
    });

    // Test 1: Drag model-d (index 3) to BEFORE model-b (index 1) -> [model-a, model-d, model-b, model-c]
    dragOnto(rows[3], rows[1], 'before');
    await flush();

    rows = qa(container, '[data-testid="auto-model-row"]');
    expect(rows.map((r) => r.getAttribute('data-model'))).toEqual([
      'model-a',
      'model-d',
      'model-b',
      'model-c',
    ]);

    // Test 2: Drag model-a (index 0) to AFTER model-b (now index 2) -> [model-d, model-b, model-a, model-c]
    rows.forEach((r, idx) => {
      r.getBoundingClientRect = () => ({
        top: 100 + idx * 40,
        bottom: 140 + idx * 40,
        height: 40,
        left: 0,
        right: 200,
        width: 200,
        x: 0,
        y: 100 + idx * 40,
        toJSON: () => {},
      });
    });
    dragOnto(rows[0], rows[2], 'after');
    await flush();

    rows = qa(container, '[data-testid="auto-model-row"]');
    expect(rows.map((r) => r.getAttribute('data-model'))).toEqual([
      'model-d',
      'model-b',
      'model-a',
      'model-c',
    ]);

    app.unmount();
  });

  it('defaults to collapsed and toggles expand/collapse via header or button, auto-expanding on add', async () => {
    const { app, container } = mountSection({
      adminWriteEnabled: true,
      autoModels: AUTO_MODELS,
      allModels: ALL_MODELS,
    });
    await flush();

    const toggle = need(q(container, 'auto-model-collapse-toggle'), 'auto-model-collapse-toggle');
    const collapsible = need(q(container, 'auto-model-collapsible'), 'auto-model-collapsible');
    expect(toggle.getAttribute('aria-expanded')).toBe('false');
    expect(collapsible.getAttribute('data-open')).toBe('false');

    // Clicking toggle expands the list
    toggle.click();
    await flush();
    expect(toggle.getAttribute('aria-expanded')).toBe('true');
    expect(collapsible.getAttribute('data-open')).toBe('true');

    // Clicking header collapses it again
    click(q(container, 'auto-model-header'), 'auto-model-header');
    await flush();
    expect(toggle.getAttribute('aria-expanded')).toBe('false');
    expect(collapsible.getAttribute('data-open')).toBe('false');

    // Adding a candidate auto-expands the list
    click(q(container, 'auto-model-add-open'), 'auto-model-add-open');
    await flush();
    const dialog = need(q(document.body, 'auto-model-picker'), 'auto-model-picker');
    const boxes = qa(dialog, '[data-testid="auto-model-option"] input');
    (boxes[2] as HTMLInputElement).click();
    await flush();
    click(q(document.body, 'auto-model-picker-confirm'), 'auto-model-picker-confirm');
    await flush();

    expect(toggle.getAttribute('aria-expanded')).toBe('true');
    expect(collapsible.getAttribute('data-open')).toBe('true');
    app.unmount();
  });
});
