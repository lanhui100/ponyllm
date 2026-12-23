// @vitest-environment happy-dom
import { describe, it, expect, vi, beforeEach } from 'vitest';
import { createApp, nextTick } from 'vue';
import ProviderCard from './ProviderCard.vue';
import { markQuotaProbed, clearQuotaProbedAt } from '../../composables/useAdminConfig';
import type { ProviderView, ModelView, KeyView } from '../../types/admin';

describe('ProviderCard UI and Phase 2 Requirements', () => {
  beforeEach(() => {
    clearQuotaProbedAt();
  });
  const mockProvider: ProviderView = {
    name: 'test-provider',
    base_url: 'https://sensitive-tokens-url.ponyjob.top/v1?token=secret123',
    default_model: 'gpt-4o',
    strategy: 'round_robin',
    billing_mode: 'metered',
    input_price: 2.0,
    cached_price: 1.0,
    output_price: 5.0,
    models: 1,
    default_protocol: 'chat',
    chat_url: null,
    messages_url: null,
    responses_url: null,
  };

  const mockModels: ModelView[] = [
    {
      name: 'gpt-4o',
      tier: 'Smart',
      context_window: '128k',
      max_output: '128k',
      thinking_default: 'Off',
      thinking_max: 'High',
      provider: 'test-provider',
    },
  ];

  const mockKeys: KeyView[] = [
    {
      id: 'key-1',
      provider: 'test-provider',
      masked_key: 'sk-proj-****',
      priority: 1,
      weight: 10,
      state: 'active',
    },
  ];

  it('renders warm orange icon, strips plaintext sensitive URL, and removes billing params', async () => {
    const container = document.createElement('div');
    document.body.appendChild(container);

    const app = createApp(ProviderCard, {
      provider: mockProvider,
      models: mockModels,
      keys: mockKeys,
      adminWriteEnabled: true,
      keyTestResults: {},
      testingKeyIds: new Set<string>(),
      defaultExpanded: true,
    });
    app.mount(container);
    await nextTick();

    // 1. Restrained frosted icon tile
    const iconContainer = container.querySelector('.w-10.h-10');
    expect(iconContainer).not.toBeNull();
    expect(iconContainer?.className).toContain('bg-[var(--surface-inset)]');

    // 2. Sensitive base_url stripped from text under name
    expect(container.textContent).not.toContain('secret123');
    expect(container.textContent).not.toContain('https://sensitive-tokens-url.ponyjob.top/v1');

    // 3. Removed "计费单价与服务商高级参数"
    expect(container.textContent).not.toContain('计费单价与服务商高级参数');

    // 4. Protocols selector (non-dropdown pills: standard provider shows chat, messages, responses, but NOT antigravity)
    const protocolSection = container.querySelector('[data-testid="protocol-section"]');
    expect(protocolSection).not.toBeNull();
    const chatPill = container.querySelector('[data-testid="protocol-pill-chat"]');
    const messagesPill = container.querySelector('[data-testid="protocol-pill-messages"]');
    const responsesPill = container.querySelector('[data-testid="protocol-pill-responses"]');
    const antigravityPill = container.querySelector('[data-testid="protocol-pill-antigravity"]');
    expect(chatPill).not.toBeNull();
    expect(messagesPill).not.toBeNull();
    expect(responsesPill).not.toBeNull();
    expect(antigravityPill).toBeNull();

    // 5. Renamed to "密钥" and "模型"
    expect(container.textContent).toContain('密钥 (1)');
    expect(container.textContent).toContain('模型 (1)');
    expect(container.textContent).not.toContain('密钥凭证');
    expect(container.textContent).not.toContain('挂载模型');

    // 6. Header badges: semantic surface & restrained mineral-sage status tokens
    const modelBadge = Array.from(container.querySelectorAll('span')).find((el) => el.textContent?.includes('模型') && el.textContent?.includes('1'));
    expect(modelBadge?.className).toContain('bg-[var(--surface-inset)]');
    expect(modelBadge?.className).toContain('text-[var(--text-secondary)]');

    const keyBadge = Array.from(container.querySelectorAll('span')).find((el) => el.textContent?.includes('密钥可用'));
    expect(keyBadge?.className).toContain('bg-[var(--status-success-bg)]');
    expect(keyBadge?.className).toContain('text-[var(--status-success-fg)]');

    app.unmount();
    document.body.removeChild(container);
  });

  it('renders refresh quota button and quota progress bars for antigravity provider keys', async () => {
    const container = document.createElement('div');
    document.body.appendChild(container);

    let testedKeyId: string | null = null;
    const antigravityProvider = {
      ...mockProvider,
      name: 'antigravity',
      default_protocol: 'antigravity',
    };
    const antigravityKeys = [
      {
        id: 'ag-key-1',
        provider: 'antigravity',
        masked_key: 'ya29.***',
        state: 'active' as const,
        priority: 1,
        weight: 10,
      },
    ];

    const mockKeyTestResults = {
      'ag-key-1': {
        success: true,
        latency_ms: 120,
        message: 'probe ok',        quota_groups: [
          {
            display_name: 'Gemini Models',
            description: 'Gemini 2.5 & 3 series',
            buckets: [
              {
                bucket_id: 'gemini-5h',
                window: '5h',
                remaining_fraction: 0.85,
                reset_time_beijing: '2026-09-10 16:00:00',
                time_until_reset: '3小时40分后',
                display_name: '5小时用量',
                description: '5-hour quota',
              },
              {
                bucket_id: 'gemini-weekly',
                window: 'weekly',
                remaining_fraction: 0.62,
                reset_time_beijing: '2026-09-14 08:00:00',
                time_until_reset: '3天后',
                display_name: '周用量',
                description: 'Weekly quota',
              },
            ],
          },
        ],
      },
    };

    const app = createApp(ProviderCard, {
      provider: antigravityProvider,
      models: [],
      keys: antigravityKeys,
      adminWriteEnabled: true,
      keyTestResults: mockKeyTestResults,
      testingKeyIds: new Set<string>(),
      defaultExpanded: true,
      'onTest-single-key': (id: string) => {
        testedKeyId = id;
      },
    });
    markQuotaProbed('ag-key-1');
    app.mount(container);
    await nextTick();

    // Toggle keys to expand
    const toggleKeysBtn = container.querySelector('[data-testid="toggle-keys-btn"]') as HTMLButtonElement;
    expect(toggleKeysBtn).not.toBeNull();
    toggleKeysBtn.click();
    await nextTick();

    // Verify individual key refresh button does NOT exist anymore
    expect(container.querySelector('[data-testid="refresh-key-quota-ag-key-1"]')).toBeNull();

    // Verify unified refresh button exists in the keys header row
    const refreshBtn = container.querySelector('[data-testid="refresh-antigravity-quota-btn"]') as HTMLButtonElement;
    expect(refreshBtn).not.toBeNull();
    refreshBtn.click();
    await nextTick();
    expect(testedKeyId).toBe('ag-key-1');

    // Verify quota container and compact capsule progress bars
    const quotaContainer = container.querySelector('[data-testid="antigravity-quota-container"]');
    expect(quotaContainer).not.toBeNull();
    const geminiCapsule = container.querySelector('[data-testid="quota-capsule-gemini"]');
    expect(geminiCapsule).not.toBeNull();
    expect(geminiCapsule?.textContent).toContain('Gemini');
    expect(geminiCapsule?.textContent).toContain('5h');
    expect(geminiCapsule?.textContent).toContain('85%');
    expect(geminiCapsule?.textContent).toContain('周');
    expect(geminiCapsule?.textContent).toContain('62%');

    // Verify progress bar has h-1 class for slimmer height
    const progressBar = geminiCapsule?.querySelector('.h-1');
    expect(progressBar).not.toBeNull();

    // Claude 胶囊已移除：上游不再下发 Claude 额度，仅展示 Gemini
    expect(container.querySelector('[data-testid="quota-capsule-claude"]')).toBeNull();

    // Verify Antigravity provider only displays Antigravity protocol pill
    const agPill = container.querySelector('[data-testid="protocol-pill-antigravity"]');
    expect(agPill).not.toBeNull();
    expect(container.querySelector('[data-testid="protocol-pill-chat"]')).toBeNull();
    expect(container.querySelector('[data-testid="protocol-pill-messages"]')).toBeNull();
    expect(container.querySelector('[data-testid="protocol-pill-responses"]')).toBeNull();

    // Verify "就绪" badge is NOT displayed for active key
    expect(container.textContent).not.toContain('就绪');

    app.unmount();
    document.body.removeChild(container);
  });

  it('renders quota progress bars even when remaining fraction is zero', async () => {
    const container = document.createElement('div');
    document.body.appendChild(container);

    const antigravityProvider = {
      ...mockProvider,
      name: 'antigravity',
      default_protocol: 'antigravity',
    };
    const antigravityKeys = [
      {
        id: 'ag-key-zero',
        provider: 'antigravity',
        masked_key: 'ya29.***',
        state: 'active' as const,
        priority: 1,
        weight: 10,
      },
    ];

    const mockKeyTestResults = {
      'ag-key-zero': {
        success: true,
        latency_ms: 100,
        message: 'probe ok',
        quota_groups: [
          {
            display_name: 'Gemini Models',
            description: 'Gemini 2.5 & 3 series',
            buckets: [
              {
                bucket_id: 'gemini-5h',
                window: '5h',
                remaining_fraction: 0,
                reset_time_beijing: '2026-09-10 20:00:00',
                time_until_reset: '4小时后',
                display_name: '5小时用量',
                description: '5-hour quota',
              },
            ],
          },
        ],
      },
    };

    const app = createApp(ProviderCard, {
      provider: antigravityProvider,
      models: [],
      keys: antigravityKeys,
      adminWriteEnabled: true,
      keyTestResults: mockKeyTestResults,
      testingKeyIds: new Set<string>(),
      defaultExpanded: true,
    });
    markQuotaProbed('ag-key-zero');
    app.mount(container);
    await nextTick();

    // Toggle keys to expand
    const toggleKeysBtn = container.querySelector('[data-testid="toggle-keys-btn"]') as HTMLButtonElement;
    toggleKeysBtn?.click();
    await nextTick();

    // Verify Gemini capsule and 0% text are displayed
    const geminiCapsule = container.querySelector('[data-testid="quota-capsule-gemini"]');
    expect(geminiCapsule).not.toBeNull();
    expect(geminiCapsule?.textContent).toContain('Gemini');
    expect(geminiCapsule?.textContent).toContain('0%');
    // 周缺席不再伪装 100%：0% 出现一次（仅 5h），周显示"--"
    expect(geminiCapsule?.textContent).toContain('--');

    // Claude 胶囊已移除：仅展示 Gemini
    expect(container.querySelector('[data-testid="quota-capsule-claude"]')).toBeNull();

    app.unmount();
    document.body.removeChild(container);
  });

  it('renders quota progress bars and cooling badge for cooling_down keys even without prior probe results', async () => {
    const container = document.createElement('div');
    document.body.appendChild(container);

    const antigravityProvider = {
      ...mockProvider,
      name: 'antigravity',
      default_protocol: 'antigravity',
    };
    const coolingKeys = [
      {
        id: 'ag-key-cooling',
        provider: 'antigravity',
        masked_key: 'ya29.***',
        state: 'cooling_down' as const,
        priority: 1,
        weight: 10,
        // 15h21m26s from the upstream quota body, as the admin API exposes it.
        cooldown_remaining_secs: 15 * 3600 + 21 * 60 + 26,
        cooldown_reset_at: new Date(Date.now() + (15 * 3600 + 21 * 60 + 26) * 1000).toISOString(),
      },
    ];

    const app = createApp(ProviderCard, {
      provider: antigravityProvider,
      models: [],
      keys: coolingKeys,
      adminWriteEnabled: true,
      keyTestResults: {},
      testingKeyIds: new Set<string>(),
      defaultExpanded: true,
    });
    app.mount(container);
    await nextTick();

    // Toggle keys to expand
    const toggleKeysBtn = container.querySelector('[data-testid="toggle-keys-btn"]') as HTMLButtonElement;
    toggleKeysBtn?.click();
    await nextTick();

    // Verify "冷却" badge is displayed
    expect(container.textContent).toContain('冷却');

    // Verify the freeze badge is followed by the upstream-advertised reset
    // time, so a cooling key shows its recovery window instead of a bare label.
    const resetHint = container.querySelector('[data-testid="key-cooldown-reset"]');
    expect(resetHint).not.toBeNull();
    expect(resetHint?.textContent).toContain('后解冻');
    expect(resetHint?.textContent).toContain('15小时');

    // Verify quota progress capsules are automatically displayed with 0% and cooling indicators
    const geminiCapsule = container.querySelector('[data-testid="quota-capsule-gemini"]');
    expect(geminiCapsule).not.toBeNull();
    expect(geminiCapsule?.textContent).toContain('Gemini');
    expect(geminiCapsule?.textContent).toContain('0%');

    // Claude 胶囊已移除：仅展示 Gemini
    expect(container.querySelector('[data-testid="quota-capsule-claude"]')).toBeNull();

    app.unmount();
    document.body.removeChild(container);
  });

  it('ticks cooldown countdown dynamically and emits cooldown-expired when countdown hits zero', async () => {
    vi.useFakeTimers();
    const container = document.createElement('div');
    document.body.appendChild(container);

    let expiredEmitted = false;
    const antigravityProvider = {
      ...mockProvider,
      name: 'antigravity',
      default_protocol: 'antigravity',
    };
    const expiringKey = [
      {
        id: 'ag-key-expiring',
        provider: 'antigravity',
        masked_key: 'ya29.***',
        state: 'cooling_down' as const,
        priority: 1,
        weight: 10,
        cooldown_remaining_secs: 2,
        cooldown_reset_at: new Date(Date.now() + 2000).toISOString(),
      },
    ];

    const app = createApp(ProviderCard, {
      provider: antigravityProvider,
      models: [],
      keys: expiringKey,
      adminWriteEnabled: true,
      keyTestResults: {},
      testingKeyIds: new Set<string>(),
      defaultExpanded: true,
      'onCooldown-expired': () => {
        expiredEmitted = true;
      },
    });
    app.mount(container);
    await nextTick();

    const toggleKeysBtn = container.querySelector('[data-testid="toggle-keys-btn"]') as HTMLButtonElement;
    toggleKeysBtn?.click();
    await nextTick();

    const resetHint = container.querySelector('[data-testid="key-cooldown-reset"]');
    expect(resetHint?.textContent).toContain('2秒后解冻');

    // Advance by 1s
    vi.advanceTimersByTime(1000);
    await nextTick();
    expect(resetHint?.textContent).toContain('1秒后解冻');

    // Advance by another 1s: reaches 0, triggers cooldown-expired
    vi.advanceTimersByTime(1000);
    await nextTick();
    expect(expiredEmitted).toBe(true);

    app.unmount();
    document.body.removeChild(container);
    vi.useRealTimers();
  });

  it('handles protocol configuration, toggling pills, and emits update-provider with validation', async () => {
    const container = document.createElement('div');
    document.body.appendChild(container);

    let updatedPayload: any = null;
    const app = createApp(ProviderCard, {
      provider: mockProvider,
      models: mockModels,
      keys: mockKeys,
      adminWriteEnabled: true,
      keyTestResults: {},
      testingKeyIds: new Set<string>(),
      defaultExpanded: true,
      'onUpdate-provider': (_name: string, payload: any) => {
        updatedPayload = payload;
      },
    });
    app.mount(container);
    await nextTick();

    // 1. Click "配置端点" button
    const editBtn = container.querySelector('[data-testid="edit-protocols-btn"]') as HTMLButtonElement;
    expect(editBtn).not.toBeNull();
    editBtn.click();
    await nextTick();

    // 2. Endpoint inputs are now displayed
    const chatInput = container.querySelector('[data-testid="chat-url-input"]') as HTMLInputElement;
    expect(chatInput).not.toBeNull();

    // 3. Toggle Anthropic Messages pill
    const messagesPill = container.querySelector('[data-testid="protocol-pill-messages"]') as HTMLButtonElement;
    messagesPill.click();
    await nextTick();
    const messagesInput = container.querySelector('[data-testid="messages-url-input"]') as HTMLInputElement;
    expect(messagesInput).not.toBeNull();

    // 4. Fill endpoints
    chatInput.value = 'https://my-openai-proxy.com/v1';
    chatInput.dispatchEvent(new Event('input'));
    messagesInput.value = 'https://my-anthropic-proxy.com/v1';
    messagesInput.dispatchEvent(new Event('input'));

    // 5. Click save
    const saveBtn = container.querySelector('[data-testid="save-protocols-btn"]') as HTMLButtonElement;
    expect(saveBtn).not.toBeNull();
    saveBtn.click();
    await nextTick();

    // 6. Verify emitted payload
    expect(updatedPayload).not.toBeNull();
    expect(updatedPayload.chat_url).toBe('https://my-openai-proxy.com/v1');
    expect(updatedPayload.messages_url).toBe('https://my-anthropic-proxy.com/v1');
    expect(updatedPayload.responses_url).toBe('');

    app.unmount();
    document.body.removeChild(container);
  });

  it('does not wipe draft protocols and custom URLs when provider prop updates during editing', async () => {
    const container = document.createElement('div');
    document.body.appendChild(container);

    const { reactive } = await import('vue');
    const reactiveProvider = reactive({ ...mockProvider });

    const app = createApp(ProviderCard, {
      provider: reactiveProvider,
      models: mockModels,
      keys: mockKeys,
      adminWriteEnabled: true,
      keyTestResults: {},
      testingKeyIds: new Set<string>(),
      defaultExpanded: true,
    });
    app.mount(container);
    await nextTick();

    // 1. Enter edit mode
    const editBtn = container.querySelector('[data-testid="edit-protocols-btn"]') as HTMLButtonElement;
    editBtn.click();
    await nextTick();

    // 2. Select Anthropic Messages protocol and enter custom URL
    const messagesPill = container.querySelector('[data-testid="protocol-pill-messages"]') as HTMLButtonElement;
    messagesPill.click();
    await nextTick();

    const messagesInput = container.querySelector('[data-testid="messages-url-input"]') as HTMLInputElement;
    expect(messagesInput).not.toBeNull();
    messagesInput.value = 'https://anthropic.direct.com/v1';
    messagesInput.dispatchEvent(new Event('input'));
    await nextTick();

    // 3. Simulate background refresh updating provider prop (e.g. 5s silent sync)
    Object.assign(reactiveProvider, {
      models: 2,
      // server state still has default chat
      default_protocol: 'chat',
      messages_url: null,
    });
    await nextTick();

    // 4. Verify draft input and selection are preserved, not wiped
    expect(container.querySelector('[data-testid="messages-url-input"]')).not.toBeNull();
    const currentInput = container.querySelector('[data-testid="messages-url-input"]') as HTMLInputElement;
    expect(currentInput.value).toBe('https://anthropic.direct.com/v1');

    const activeMessagesPill = container.querySelector('[data-testid="protocol-pill-messages"]');
    expect(activeMessagesPill?.className).toContain('bg-[var(--action-primary-bg)]');

    app.unmount();
    document.body.removeChild(container);
  });
});

// ---------------------------------------------------------------------------
// Regression: multi-select must persist. A selected protocol with an empty
// custom URL is backfilled with base_url as an explicit declaration — backend
// only trusts default_protocol + per-protocol URLs, a bare pill selection is
// lost on the next render otherwise (chat+responses could never stay selected).
// ---------------------------------------------------------------------------
describe('ProviderCard protocol multi-select persistence', () => {
  function mountCard(provider: any, keys: KeyView[] = []) {
    const container = document.createElement('div');
    document.body.appendChild(container);
    let updatedPayload: any = null;
    const app = createApp(ProviderCard, {
      provider,
      models: [],
      keys,
      adminWriteEnabled: true,
      keyTestResults: {},
      testingKeyIds: new Set<string>(),
      defaultExpanded: true,
      'onUpdate-provider': (_name: string, payload: any) => {
        updatedPayload = payload;
      },
    });
    app.mount(container);
    return { app, container, getPayload: () => updatedPayload };
  }

  const baseProvider = {
    name: 'moyo-like',
    base_url: 'https://v1.cdks.work/v1',
    default_model: 'gpt-5.6-terra',
    strategy: 'priority',
    billing_mode: 'metered',
    input_price: 0,
    cached_price: 0,
    output_price: 0,
    models: 1,
    default_protocol: 'chat',
    chat_url: null,
    messages_url: null,
    responses_url: null,
  };

  it('backfills selected-but-empty protocol URLs with base_url on save', async () => {
    const { app, container, getPayload } = mountCard({ ...baseProvider });
    await nextTick();

    (container.querySelector('[data-testid="edit-protocols-btn"]') as HTMLButtonElement).click();
    await nextTick();
    // Select responses alongside the initially-active chat (no custom URLs typed).
    (container.querySelector('[data-testid="protocol-pill-responses"]') as HTMLButtonElement).click();
    await nextTick();
    (container.querySelector('[data-testid="save-protocols-btn"]') as HTMLButtonElement).click();
    await nextTick();

    const payload = getPayload();
    expect(payload).not.toBeNull();
    expect(payload.chat_url).toBe('https://v1.cdks.work/v1');
    expect(payload.responses_url).toBe('https://v1.cdks.work/v1');
    expect(payload.messages_url).toBe('');
    expect(payload.default_protocol).toBe('chat');
    app.unmount();
    document.body.removeChild(container);
  });

  it('re-renders both pills as active after the backfilled URLs land', async () => {
    const landed = {
      ...baseProvider,
      chat_url: 'https://v1.cdks.work/v1',
      responses_url: 'https://v1.cdks.work/v1',
    };
    const { app, container } = mountCard(landed);
    await nextTick();

    const chat = container.querySelector('[data-testid="protocol-pill-chat"]') as HTMLElement;
    const responses = container.querySelector('[data-testid="protocol-pill-responses"]') as HTMLElement;
    expect(chat.className).toContain('bg-[var(--action-primary-bg)]');
    expect(responses.className).toContain('bg-[var(--action-primary-bg)]');
    app.unmount();
    document.body.removeChild(container);
  });

  it('renders differentiated disabled badges (凭据失效, 需验证, 违规停用, 已禁用) and info icon', async () => {
    const invalidGrantKey: KeyView = {
      id: 'key-disabled-1',
      provider: 'test-provider',
      masked_key: 'sk-proj-****',
      priority: 1,
      weight: 10,
      state: 'disabled',
      disabled_reason: 'OAuth refresh rejected (400 Bad Request): {"error": "invalid_grant"}',
    };
    const validationRequiredKey: KeyView = {
      id: 'key-validation-1',
      provider: 'test-provider',
      masked_key: 'sk-proj-****',
      priority: 2,
      weight: 10,
      state: 'disabled',
      disabled_reason: 'Google account verification required (VALIDATION_REQUIRED): Verify your account to continue.',
    };
    const policyViolationKey: KeyView = {
      id: 'key-policy-1',
      provider: 'test-provider',
      masked_key: 'sk-proj-****',
      priority: 3,
      weight: 10,
      state: 'disabled',
      disabled_reason: 'Account policy violation / Terms of Service suspension (permanent isolate)',
    };
    const plainDisabledKey: KeyView = {
      id: 'key-plain-1',
      provider: 'test-provider',
      masked_key: 'sk-proj-****',
      priority: 4,
      weight: 10,
      state: 'disabled',
      disabled_reason: 'Manually isolated by admin',
    };

    const { app, container } = mountCard({ ...baseProvider }, [
      invalidGrantKey,
      validationRequiredKey,
      policyViolationKey,
      plainDisabledKey,
    ]);
    await nextTick();

    const badge1 = container.querySelector('[data-testid="key-state-badge-key-disabled-1"]');
    expect(badge1?.textContent).toContain('凭据失效');

    const badge2 = container.querySelector('[data-testid="key-state-badge-key-validation-1"]');
    expect(badge2?.textContent).toContain('需验证');

    const badge3 = container.querySelector('[data-testid="key-state-badge-key-policy-1"]');
    expect(badge3?.textContent).toContain('违规停用');

    const badge4 = container.querySelector('[data-testid="key-state-badge-key-plain-1"]');
    expect(badge4?.textContent).toContain('已禁用');

    const tooltipTrigger = container.querySelector('[data-testid="key-disabled-tooltip-trigger-key-disabled-1"]');
    expect(tooltipTrigger).not.toBeNull();
    // Info icon is removed in favor of badge tooltip trigger
    const infoIcon = container.querySelector('[data-testid="key-disabled-info-key-disabled-1"]');
    expect(infoIcon).toBeNull();

    app.unmount();
    document.body.removeChild(container);
  });

  it('renders reauthorize button for disabled antigravity keys and emits reauthorize', async () => {
    const disabledKey: KeyView = {
      id: 'ag-burned@gmail.com',
      provider: 'antigravity',
      masked_key: 'sk-proj-****',
      priority: 1,
      weight: 10,
      state: 'disabled',
      disabled_reason: 'OAuth refresh rejected (400 Bad Request): invalid_grant',
    };
    const reauthSpy = vi.fn();
    const container = document.createElement('div');
    document.body.appendChild(container);
    const app = createApp(ProviderCard, {
      provider: { ...baseProvider, name: 'antigravity', default_protocol: 'antigravity' },
      models: [],
      keys: [disabledKey],
      adminWriteEnabled: true,
      keyTestResults: {},
      testingKeyIds: new Set<string>(),
      defaultExpanded: true,
      'onReauthorize': reauthSpy,
    });
    app.mount(container);
    await nextTick();

    const reauthBtn = container.querySelector('[data-testid="reauthorize-key-ag-burned@gmail.com"]') as HTMLElement;
    expect(reauthBtn).not.toBeNull();
    (reauthBtn as HTMLButtonElement).click();
    await nextTick();
    expect(reauthSpy).toHaveBeenCalledWith('antigravity', 'ag-burned@gmail.com');

    app.unmount();
    document.body.removeChild(container);
  });
});


describe('ProviderCard Stage 3 Hotspot-Tiered L1/L2/L3 & Security Contracts', () => {
  const baseProvider: ProviderView = {
    name: 'edge-vendor',
    base_url: 'https://api.edge-vendor.com/v1?token=super-secret-query',
    default_model: 'edge-1',
    strategy: 'priority',
    billing_mode: 'metered',
    input_price: 0,
    cached_price: 0,
    output_price: 0,
    models: 0,
    default_protocol: 'chat',
    chat_url: 'https://user:pass@api.edge-vendor.com/v1?token=super-secret-query',
    messages_url: null,
    responses_url: null,
    proxy: 'http://secretuser:secretpass@127.0.0.1:7890',
    egress_pool: ['direct', 'http://127.0.0.1:8899'],
    egress_strategy: 'round_robin',
  };

  it('shows L1 expert-modified dot, redacts L2 URLs and proxy credentials, and isolates per-field dirty flags', async () => {
    const container = document.createElement('div');
    document.body.appendChild(container);
    const updateSpy = vi.fn().mockResolvedValue(undefined);

    const app = createApp(ProviderCard, {
      provider: { ...baseProvider },
      models: [],
      keys: [],
      adminWriteEnabled: true,
      keyTestResults: {},
      testingKeyIds: new Set<string>(),
      defaultExpanded: true,
      'onUpdate-provider': updateSpy,
    });
    app.mount(container);
    await nextTick();

    // L1 expert-modified dot is visible
    const dot = container.querySelector('[data-testid="provider-expert-modified-dot"]');
    expect(dot).not.toBeNull();
    expect(dot?.textContent).toContain('项自定义');

    // L2 view mode MUST NOT leak query tokens, userinfo, or proxy credentials
    expect(container.textContent).not.toContain('super-secret-query');
    expect(container.textContent).not.toContain('user:pass');
    expect(container.textContent).not.toContain('secretuser');
    expect(container.textContent).not.toContain('secretpass');
    expect(container.textContent).toContain('出口池: 2 节点');

    // Enter edit mode and open L3 egress collapsible
    (container.querySelector('[data-testid="edit-protocols-btn"]') as HTMLButtonElement).click();
    await nextTick();
    const egressToggle = container.querySelector('[data-testid="provider-l3-egress-toggle"]') as HTMLButtonElement;
    expect(egressToggle.getAttribute('aria-expanded')).toBe('false');
    egressToggle.click();
    await nextTick();
    expect(egressToggle.getAttribute('aria-expanded')).toBe('true');

    // Touch ONLY egress_strategy: MUST NOT re-submit redacted egress_pool or wipe proxy
    const strategySelect = container.querySelector('[data-testid="provider-egress-strategy-select"]') as HTMLSelectElement;
    strategySelect.value = 'priority';
    strategySelect.dispatchEvent(new Event('change'));
    await nextTick();

    (container.querySelector('[data-testid="save-protocols-btn"]') as HTMLButtonElement).click();
    await nextTick();
    await new Promise((r) => setTimeout(r, 10));

    expect(updateSpy).toHaveBeenCalledTimes(1);
    const payload = updateSpy.mock.calls[0][1];
    expect(payload.egress_strategy).toBe('priority');
    expect(payload).not.toHaveProperty('egress_pool');
    expect(payload).not.toHaveProperty('proxy');

    app.unmount();
    container.remove();
  });

  it('sends empty string when clearing proxy and rejects socks5 or malformed proxy URLs without echoing credentials', async () => {
    const container = document.createElement('div');
    document.body.appendChild(container);
    const updateSpy = vi.fn().mockResolvedValue(undefined);

    const app = createApp(ProviderCard, {
      provider: { ...baseProvider, chat_url: null, egress_pool: null },
      models: [],
      keys: [],
      adminWriteEnabled: true,
      keyTestResults: {},
      testingKeyIds: new Set<string>(),
      defaultExpanded: true,
      'onUpdate-provider': updateSpy,
    });
    app.mount(container);
    await nextTick();

    (container.querySelector('[data-testid="edit-protocols-btn"]') as HTMLButtonElement).click();
    await nextTick();
    (container.querySelector('[data-testid="provider-l3-egress-toggle"]') as HTMLButtonElement).click();
    await nextTick();

    // 1. Reject socks5 proxy URL
    const proxyInput = container.querySelector('[data-testid="provider-proxy-input"]') as HTMLInputElement;
    proxyInput.value = 'socks5://user:pass@127.0.0.1:1080';
    proxyInput.dispatchEvent(new Event('input'));
    await nextTick();
    (container.querySelector('[data-testid="save-protocols-btn"]') as HTMLButtonElement).click();
    await nextTick();
    expect(updateSpy).not.toHaveBeenCalled();

    // 2. Clear proxy -> sends "" (not null) to match backend clear contract
    proxyInput.value = '';
    proxyInput.dispatchEvent(new Event('input'));
    await nextTick();
    (container.querySelector('[data-testid="save-protocols-btn"]') as HTMLButtonElement).click();
    await nextTick();
    await new Promise((r) => setTimeout(r, 10));

    expect(updateSpy).toHaveBeenCalledTimes(1);
    expect(updateSpy.mock.calls[0][1].proxy).toBe('');

    app.unmount();
    container.remove();
  });
});
