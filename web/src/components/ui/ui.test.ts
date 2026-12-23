// @vitest-environment happy-dom
import { describe, it, expect, beforeEach, afterEach } from 'vitest';
import { createApp, nextTick, h } from 'vue';
import Icons from './Icons.vue';
import UiTooltip from './UiTooltip.vue';
import UiButton from './UiButton.vue';
import UiBadge from './UiBadge.vue';
import UiCollapsible from './UiCollapsible.vue';
import UiToast from './UiToast.vue';
import UiInput from './UiInput.vue';
import UiSelect from './UiSelect.vue';
import UiModal from './UiModal.vue';
import UiSegmentedControl from './UiSegmentedControl.vue';
import UiPageHeader from './UiPageHeader.vue';
import UiEmptyState from './UiEmptyState.vue';
import { toast, useToast } from '../../composables/useToast';

describe('UI Primitives & Modern Design System', () => {
  let container: HTMLDivElement;

  beforeEach(() => {
    container = document.createElement('div');
    document.body.appendChild(container);
  });

  afterEach(() => {
    document.body.removeChild(container);
  });

  it('renders SVG icon correctly', async () => {
    const app = createApp({
      render: () => h(Icons, { name: 'zap', size: 18 }),
    });
    app.mount(container);
    await nextTick();

    const svg = container.querySelector('svg');
    expect(svg).not.toBeNull();
    expect(svg?.getAttribute('width')).toBe('18px');
    app.unmount();
  });

  it('renders button with variants and handles click', async () => {
    let clicked = false;
    const app = createApp({
      render: () =>
        h(
          UiButton,
          {
            variant: 'ghost',
            size: 'icon',
            onClick: () => {
              clicked = true;
            },
          },
          () => 'Click me'
        ),
    });
    app.mount(container);
    await nextTick();

    const btn = container.querySelector('button');
    expect(btn?.className).toContain('bg-transparent');
    btn?.click();
    expect(clicked).toBe(true);
    app.unmount();
  });

  it('renders badge with teal variant and optional status dot', async () => {
    const app = createApp({
      render: () => h(UiBadge, { variant: 'teal', dot: true }, () => 'Telemetry'),
    });
    app.mount(container);
    await nextTick();

    const badge = container.querySelector('span');
    expect(badge?.className).toContain('bg-[var(--status-sky-bg)]');
    expect(badge?.className).toContain('text-[var(--status-sky-fg)]');
    const dot = badge?.querySelector('span[aria-hidden="true"]');
    expect(dot).not.toBeNull();
    expect(dot?.className).toContain('bg-[var(--status-success-dot)]');
    app.unmount();
  });

  it('renders badge with soft tint variants', async () => {
    const app = createApp({
      render: () => h(UiBadge, { variant: 'success' }, () => 'Active'),
    });
    app.mount(container);
    await nextTick();

    const badge = container.querySelector('span');
    expect(badge?.className).toContain('bg-[var(--status-success-bg)]');
    expect(badge?.className).toContain('text-[var(--status-success-fg)]');
    expect(badge?.textContent).toBe('Active');
    app.unmount();
  });

  it('renders tooltip on hover', async () => {
    const app = createApp({
      render: () =>
        h(
          UiTooltip,
          { content: '测速探针说明' },
          () => h('button', { id: 'target' }, 'Hover target')
        ),
    });
    app.mount(container);
    await nextTick();

    const target = container.querySelector('#target');
    expect(target).not.toBeNull();

    // Trigger mouseenter on parent container
    const wrapper = container.firstElementChild as HTMLElement;
    wrapper.dispatchEvent(new MouseEvent('mouseenter'));

    // Wait for tooltip delay (120ms)
    await new Promise((r) => setTimeout(r, 150));
    await nextTick();

    const tip = document.body.querySelector('[data-testid="ui-tooltip"]') || container.querySelector('[data-testid="ui-tooltip"]');
    expect(tip).not.toBeNull();
    expect(tip?.textContent?.trim()).toBe('测速探针说明');
    app.unmount();
  });

  it('clamps tooltip inside viewport on left edge', async () => {
    Object.defineProperty(window, 'innerWidth', { value: 1024, configurable: true });
    const app = createApp({
      render: () =>
        h(
          UiTooltip,
          { content: '左边缘方块' },
          () => h('button', { id: 'target-left' }, 'Hover target')
        ),
    });
    app.mount(container);
    await nextTick();

    // 原型级分发 mock：锚点贴左（热力图最左一列），tooltip 宽 200px 居中会溢出左侧
    const anchorRect = { top: 200, bottom: 214, left: 4, right: 18, width: 14, height: 14, x: 4, y: 200, toJSON: () => {} };
    const tipRect = { top: 150, bottom: 190, left: -89, right: 111, width: 200, height: 40, x: -89, y: 150, toJSON: () => {} };
    const orig = HTMLElement.prototype.getBoundingClientRect;
    HTMLElement.prototype.getBoundingClientRect = function () {
      if (this.getAttribute?.('data-testid') === 'ui-tooltip') return tipRect as DOMRect;
      if (this.querySelector?.('#target-left')) return anchorRect as DOMRect;
      return orig.call(this);
    };
    try {
      const wrapper = container.firstElementChild as HTMLElement;
      wrapper.dispatchEvent(new MouseEvent('mouseenter'));

      await new Promise((r) => setTimeout(r, 150));
      await nextTick();
      await nextTick();

      const tip = document.body.querySelector('[data-testid="ui-tooltip"]') as HTMLElement;
      expect(tip).not.toBeNull();
      // 左侧钳位：left 收敛到安全边距，且不再是居中 translate(-50%)
      expect(tip.style.left).toBe('8px');
      expect(tip.style.transform).toContain('translate(0');
    } finally {
      HTMLElement.prototype.getBoundingClientRect = orig;
    }
    app.unmount();
  });

  it('flips tooltip below anchor when top space is insufficient', async () => {
    Object.defineProperty(window, 'innerWidth', { value: 1024, configurable: true });
    const app = createApp({
      render: () =>
        h(
          UiTooltip,
          { content: '顶部方块' },
          () => h('button', { id: 'target-top' }, 'Hover target')
        ),
    });
    app.mount(container);
    await nextTick();

    // 模拟贴顶方块：顶部仅 20px，tooltip 高 60px 放不下
    const anchorRect = { top: 20, bottom: 34, left: 500, right: 514, width: 14, height: 14, x: 500, y: 20, toJSON: () => {} };
    const tipRect = { top: -46, bottom: 14, left: 457, right: 557, width: 100, height: 60, x: 457, y: -46, toJSON: () => {} };
    const orig = HTMLElement.prototype.getBoundingClientRect;
    HTMLElement.prototype.getBoundingClientRect = function () {
      if (this.getAttribute?.('data-testid') === 'ui-tooltip') return tipRect as DOMRect;
      if (this.querySelector?.('#target-top')) return anchorRect as DOMRect;
      return orig.call(this);
    };
    try {
      const wrapper = container.firstElementChild as HTMLElement;
      wrapper.dispatchEvent(new MouseEvent('mouseenter'));

      await new Promise((r) => setTimeout(r, 150));
      await nextTick();
      await nextTick();

      const tip = document.body.querySelector('[data-testid="ui-tooltip"]') as HTMLElement;
      expect(tip).not.toBeNull();
      // 翻转到底部：top = anchor.bottom + 6 = 40px，且无 -100% 上移
      expect(tip.style.top).toBe('40px');
      expect(tip.style.transform).not.toContain('-100%');
    } finally {
      HTMLElement.prototype.getBoundingClientRect = orig;
    }
    app.unmount();
  });

  it('renders collapsible container according to open prop', async () => {
    const app = createApp({
      render: () =>
        h(
          UiCollapsible,
          { open: true },
          () => h('div', { id: 'inner' }, 'Inner Content')
        ),
    });
    app.mount(container);
    await nextTick();

    const inner = container.querySelector('#inner');
    expect(inner).not.toBeNull();
    expect(inner?.textContent).toBe('Inner Content');
    app.unmount();
  });

  it('renders bottom-right glassmorphism toast with semantic colors and icons', async () => {
    const app = createApp({
      render: () => h(UiToast),
    });
    app.mount(container);
    await nextTick();

    toast.success('配置同步成功');
    await nextTick();

    const toastEl = container.querySelector('[data-testid="ui-toast"]');
    expect(toastEl).not.toBeNull();
    // 右下角锚定类（不再居中）
    expect(toastEl?.className).toContain('bottom-6');
    expect(toastEl?.className).toContain('right-6');
    expect(toastEl?.className).not.toContain('top-1/2');
    expect(toastEl?.className).not.toContain('left-1/2');
    expect(toastEl?.className).not.toContain('-translate-x-1/2');
    expect(toastEl?.className).not.toContain('-translate-y-1/2');

    // 文本与图标
    const msgEl = container.querySelector('[data-testid="toast-message"]');
    expect(msgEl?.textContent?.trim()).toBe('配置同步成功');
    const iconWrap = container.querySelector('[data-testid="toast-icon-wrap"]');
    expect(iconWrap?.className).toContain('text-[var(--status-success-fg)]');

    // 手动关闭
    const closeBtn = container.querySelector('[data-testid="toast-close-btn"]') as HTMLButtonElement;
    expect(closeBtn).not.toBeNull();
    expect(closeBtn.className).toContain('rounded-full');
    expect(closeBtn.className).toContain('hover:bg-[var(--surface-hover)]');
    expect(closeBtn.className).toContain('border-0');
    expect(closeBtn.className).toContain('top-2.5');
    expect(closeBtn.className).toContain('right-2.5');
    closeBtn.click();
    await nextTick();

    const { currentToast } = useToast();
    expect(currentToast.value).toBeNull();
    app.unmount();
  });

  it('handles confirm dialog mode with secondary confirmation promise resolution', async () => {
    const app = createApp({
      render: () => h(UiToast),
    });
    app.mount(container);
    await nextTick();

    let confirmResult: boolean | null = null;
    const confirmPromise = toast.confirm({
      title: '确认删除密钥',
      message: '确定要删除该密钥吗？',
      confirmText: '彻底删除',
      variant: 'destructive',
    }).then((res) => {
      confirmResult = res;
      return res;
    });

    await nextTick();

    // 遮罩层出现
    const overlay = container.querySelector('[data-testid="toast-overlay"]');
    expect(overlay).not.toBeNull();

    // 二次确认仍为屏幕居中模态，不随轻提示移向右下角
    const confirmEl = container.querySelector('[data-testid="ui-toast"]');
    expect(confirmEl?.className).toContain('top-1/2');
    expect(confirmEl?.className).toContain('left-1/2');
    expect(confirmEl?.className).toContain('-translate-x-1/2');
    expect(confirmEl?.className).toContain('-translate-y-1/2');
    expect(confirmEl?.className).not.toContain('bottom-6');
    expect(confirmEl?.className).not.toContain('right-6');

    // 检查按钮与文案
    const titleEl = container.querySelector('[data-testid="toast-title"]');
    expect(titleEl?.textContent).toContain('确认删除密钥');
    const okBtn = container.querySelector('[data-testid="toast-ok-btn"]') as HTMLButtonElement;
    expect(okBtn).not.toBeNull();
    expect(okBtn.textContent).toContain('彻底删除');

    // 点击确定
    okBtn.click();
    await confirmPromise;
    expect(confirmResult).toBe(true);

    await nextTick();
    const { currentToast } = useToast();
    expect(currentToast.value).toBeNull();
    app.unmount();
  });

  it('renders UiInput and UiSelect with unified orange focus ring and v-model updates', async () => {
    let inputVal: string | number = '';
    let selectVal = 'a';
    const app = createApp({
      render: () =>
        h('div', [
          h(UiInput, {
            modelValue: inputVal,
            placeholder: 'Enter key',
            'onUpdate:modelValue': (v: string | number) => {
              inputVal = v;
            },
          }),
          h(
            UiSelect,
            {
              modelValue: selectVal,
              mono: true,
              'onUpdate:modelValue': (v: string) => {
                selectVal = v;
              },
            },
            () => [h('option', { value: 'a' }, 'A'), h('option', { value: 'b' }, 'B')]
          ),
        ]),
    });
    app.mount(container);
    await nextTick();

    const inp = container.querySelector('input') as HTMLInputElement;
    expect(inp.className).toContain('focus:border-[var(--accent-primary)]');
    expect(inp.className).toContain('read-only:bg-[var(--surface-inset)]');
    inp.value = 'sk-test';
    inp.dispatchEvent(new Event('input'));
    expect(inputVal).toBe('sk-test');

    const sel = container.querySelector('select') as HTMLSelectElement;
    expect(sel.className).toContain('focus:border-brand-500');
    expect(sel.className).toContain('font-mono');
    sel.value = 'b';
    sel.dispatchEvent(new Event('change'));
    expect(selectVal).toBe('b');

    app.unmount();
  });

  it('renders UiModal with L3 glass-overlay, teleports to body, and closes on Escape key', async () => {
    let closed = false;
    const app = createApp({
      render: () =>
        h(
          UiModal,
          {
            open: true,
            testid: 'sample-modal',
            onClose: () => {
              closed = true;
            },
          },
          () => h('div', 'Modal Body')
        ),
    });
    app.mount(container);
    await nextTick();

    // Teleport 到 document.body 下，不留在局部容器内部
    expect(container.querySelector('[data-testid="sample-modal"]')).toBeNull();
    expect(container.querySelector('[role="dialog"]')).toBeNull();

    const backdrop = document.body.querySelector('[data-testid="sample-modal"]');
    expect(backdrop).not.toBeNull();
    expect(backdrop?.parentElement).toBe(document.body);

    const dialog = document.body.querySelector('[role="dialog"]');
    expect(dialog).not.toBeNull();
    expect(dialog?.className).toContain('glass-overlay');

    window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }));
    expect(closed).toBe(true);
    app.unmount();
  });

  it('renders UiSegmentedControl and supports click and ArrowRight navigation', async () => {
    let current = '24h';
    const app = createApp({
      render: () =>
        h(UiSegmentedControl, {
          modelValue: current,
          options: [
            { value: '1h', label: '1小时' },
            { value: '24h', label: '24小时' },
            { value: '7d', label: '7天' },
          ],
          'onUpdate:modelValue': (v: string) => {
            current = v;
          },
        }),
    });
    app.mount(container);
    await nextTick();

    const btns = Array.from(container.querySelectorAll('button'));
    expect(btns.length).toBe(3);
    expect(btns[1].getAttribute('aria-pressed')).toBe('true');

    btns[1].focus();
    btns[1].dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowRight' }));
    expect(current).toBe('7d');
    expect(document.activeElement).toBe(btns[2]);

    btns[0].click();
    expect(current).toBe('1h');
    app.unmount();
  });

  it('renders UiPageHeader and UiEmptyState cleanly', async () => {
    const app = createApp({
      render: () =>
        h('div', [
          h(UiPageHeader, { title: '模型管理', description: '统一治理面板' }),
          h(UiEmptyState, { icon: 'key', title: '暂无数据', compact: true }),
        ]),
    });
    app.mount(container);
    await nextTick();

    expect(container.querySelector('h1')?.textContent).toContain('模型管理');
    expect(container.textContent).toContain('暂无数据');
    app.unmount();
  });
});
