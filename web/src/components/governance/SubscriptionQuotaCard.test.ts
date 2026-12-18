// @vitest-environment happy-dom
import { describe, it, expect, vi } from 'vitest';
import { createApp, nextTick } from 'vue';
import SubscriptionQuotaCard, {
  type SubscriptionQuotaWindow,
  type SubscriptionAccountRow,
} from './SubscriptionQuotaCard.vue';

describe('SubscriptionQuotaCard', () => {
  const sampleWindows: SubscriptionQuotaWindow[] = [
    {
      id: '5h',
      label: '5h 窗口',
      remainingPercent: 82,
      resetHint: '2小时后重置',
      usedTokens: 120_000,
      capacityTokens: 600_000,
    },
    {
      id: 'weekly',
      label: '周配额',
      remainingPercent: 40,
      resetHint: '4天后重置',
    },
  ];

  const sampleAccounts: SubscriptionAccountRow[] = [
    {
      id: 'acc-1',
      label: 'alpha@example.com',
      state: 'active',
      tierLabel: 'Pro',
      windowPercents: { '5h': 82, weekly: 40 },
    },
    {
      id: 'acc-2',
      label: 'beta@example.com',
      state: 'cooling_down',
      windowPercents: { '5h': Number.NaN, weekly: 145 },
      resetHint: '15分钟后解冻',
    },
  ];

  it('renders L1 multi-window progress bars with ARIA and keeps L2 account breakdown collapsed by default', async () => {
    const container = document.createElement('div');
    document.body.appendChild(container);
    const onRefresh = vi.fn();

    const app = createApp(SubscriptionQuotaCard, {
      providerName: 'codex-subscription',
      subtitle: '多窗口订阅配额池',
      windows: sampleWindows,
      totalAccounts: 2,
      activeAccounts: 1,
      coolingAccounts: 1,
      disabledAccounts: 0,
      accounts: sampleAccounts,
      adminWriteEnabled: true,
      onRefresh,
    });
    app.mount(container);
    await nextTick();

    expect(container.textContent).toContain('codex-subscription');
    expect(container.querySelector('[data-testid="subscription-availability-pill"]')?.textContent).toContain('1/2 可用');

    const w5h = container.querySelector('[data-testid="subscription-window-5h"]');
    const wWeekly = container.querySelector('[data-testid="subscription-window-weekly"]');
    expect(w5h?.textContent).toContain('82%');
    expect(w5h?.textContent).toContain('2小时后重置');
    expect(wWeekly?.textContent).toContain('40%');

    const progressbar = w5h?.querySelector('[role="progressbar"]');
    expect(progressbar).not.toBeNull();
    expect(progressbar?.getAttribute('aria-valuenow')).toBe('82');
    expect(progressbar?.getAttribute('aria-valuemin')).toBe('0');
    expect(progressbar?.getAttribute('aria-valuemax')).toBe('100');

    // Refresh button emits refresh
    const refreshBtn = container.querySelector('[data-testid="subscription-refresh-btn"]') as HTMLButtonElement;
    refreshBtn.click();
    await nextTick();
    expect(onRefresh).toHaveBeenCalledTimes(1);

    // L2 accounts toggle starts collapsed (aria-expanded="false") and expands inline
    const toggleBtn = container.querySelector('[data-testid="subscription-accounts-toggle"]') as HTMLButtonElement;
    expect(toggleBtn.getAttribute('aria-expanded')).toBe('false');
    expect(toggleBtn.textContent).toContain('查看 2 个账号明细');
    const collapsible = container.querySelector('[data-open]') as HTMLElement | null;
    expect(collapsible?.getAttribute('data-open')).toBe('false');

    toggleBtn.click();
    await nextTick();
    expect(toggleBtn.getAttribute('aria-expanded')).toBe('true');
    expect(toggleBtn.textContent).toContain('收起账号明细');
    expect(collapsible?.getAttribute('data-open')).toBe('true');

    const acc1 = container.querySelector('[data-testid="subscription-account-acc-1"]');
    const acc2 = container.querySelector('[data-testid="subscription-account-acc-2"]');
    expect(acc1?.textContent).toContain('alpha@example.com');
    expect(acc2?.textContent).toContain('冷却中');
    // L2 NaN renders "--" and >100 clamps to "100%"
    expect(acc2?.textContent).toContain('5h 窗口 --');
    expect(acc2?.textContent).toContain('周配额 100%');
    expect(acc2?.textContent).not.toContain('NaN');

    app.unmount();
    container.remove();
  });

  it('normalizes null, NaN, Infinity, -Infinity, negative, and >100 values safely', async () => {
    const container = document.createElement('div');
    document.body.appendChild(container);

    const app = createApp(SubscriptionQuotaCard, {
      providerName: 'custom-plugin',
      windows: [
        { id: 'unknown', label: '日配额', remainingPercent: null },
        { id: 'nan', label: 'NaN配额', remainingPercent: Number.NaN },
        { id: 'inf', label: '正无穷', remainingPercent: Number.POSITIVE_INFINITY },
        { id: 'ninf', label: '负无穷', remainingPercent: Number.NEGATIVE_INFINITY },
        { id: 'neg', label: '负值', remainingPercent: -15 },
        { id: 'over', label: '月配额', remainingPercent: 140 },
      ],
      totalAccounts: 1,
      activeAccounts: 1,
    });
    app.mount(container);
    await nextTick();

    expect(container.querySelector('[data-testid="subscription-window-unknown"]')?.textContent).toContain('--');
    expect(container.querySelector('[data-testid="subscription-window-nan"]')?.textContent).toContain('--');
    expect(container.querySelector('[data-testid="subscription-window-inf"]')?.textContent).toContain('--');
    expect(container.querySelector('[data-testid="subscription-window-ninf"]')?.textContent).toContain('--');
    expect(container.querySelector('[data-testid="subscription-window-neg"]')?.textContent).toContain('0%');
    expect(container.querySelector('[data-testid="subscription-window-over"]')?.textContent).toContain('100%');

    app.unmount();
    container.remove();
  });
});
