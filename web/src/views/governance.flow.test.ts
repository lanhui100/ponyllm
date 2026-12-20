// @vitest-environment happy-dom
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { createApp, nextTick } from 'vue';
import { createPinia, setActivePinia } from 'pinia';
import { createRouter, createMemoryHistory } from 'vue-router';
import GovernanceView from './GovernanceView.vue';
import { useSessionStore } from '../stores/session';
import { adminApi } from '../lib/adminApi';
import { PreconditionFailedError } from '../lib/alova';
import type {
  OverviewView,
  ProviderView,
  ModelView,
  KeyView,
  CreateKeyResponse,
} from '../types/admin';

describe('GovernanceView End-to-End User Flow (WEB-04)', () => {
  let router: ReturnType<typeof createRouter>;
  let pinia: ReturnType<typeof createPinia>;
  let container: HTMLDivElement;

  const mockOverviewReadonly: OverviewView = {
    version: '0.2.26',
    bind: '127.0.0.1:8080',
    auth_mode: 'token',
    providers: 1,
    keys: 1,
    keys_active: 1,
    hot_reload_ms: 1000,
    admin_write_enabled: false,
    config_version: 10,
  };

  const mockOverviewWritable: OverviewView = {
    ...mockOverviewReadonly,
    admin_write_enabled: true,
  };

  const mockProviders: ProviderView[] = [
    {
      name: 'openai',
      base_url: 'https://api.openai.com/v1',
      default_model: 'gpt-4o',
      strategy: 'economy',
      billing_mode: 'token',
      input_price: 2.5,
      cached_price: 1.25,
      output_price: 10.0,
      models: 1,
    },
  ];

  const mockModels: ModelView[] = [
    {
      name: 'gpt-4o',
      tier: 'Smart',
      context_window: '128k',
      max_output: '128k',
      thinking_default: 'Off',
      thinking_max: 'High',
    },
  ];

  const mockKeys: KeyView[] = [
    {
      id: 'key-01',
      provider: 'openai',
      masked_key: 'sk-proj-****',
      priority: 1,
      weight: 10,
      state: 'active',
    },
  ];

  beforeEach(() => {
    window.sessionStorage?.clear();
    pinia = createPinia();
    setActivePinia(pinia);
    router = createRouter({
      history: createMemoryHistory(),
      routes: [
        { path: '/', redirect: '/governance' },
        { path: '/dashboard', component: { template: '<div>dashboard</div>' } },
        { path: '/recorder', component: { template: '<div>recorder</div>' } },
        { path: '/governance', component: GovernanceView },
      ],
    });
    container = document.createElement('div');
    document.body.appendChild(container);
  });

  afterEach(() => {
    vi.restoreAllMocks();
    document.body.removeChild(container);
  });

  it('Flow 1: Readonly mode renders readonly banner and disables CUD buttons', async () => {
    const session = useSessionStore(pinia);
    session.login('sk-admin-token');

    vi.spyOn(adminApi, 'getOverview').mockReturnValue({ send: () => Promise.resolve(mockOverviewReadonly) } as any);
    vi.spyOn(adminApi, 'getProviders').mockReturnValue({ send: () => Promise.resolve(mockProviders) } as any);
    vi.spyOn(adminApi, 'getModels').mockReturnValue({ send: () => Promise.resolve(mockModels) } as any);
    vi.spyOn(adminApi, 'getKeys').mockReturnValue({ send: () => Promise.resolve(mockKeys) } as any);

    const app = createApp(GovernanceView);
    app.use(router);
    app.use(pinia);
    app.mount(container);

    await nextTick();
    await new Promise((r) => setTimeout(r, 10));

    // Assert readonly banner exists
    const banner = container.querySelector('[data-testid="readonly-banner"]');
    expect(banner).not.toBeNull();
    expect(banner?.textContent).toContain('只读治理模式');

    // Assert Add Provider button is disabled
    const addProviderBtn = container.querySelector('[data-testid="add-provider-btn"]') as HTMLButtonElement;
    expect(addProviderBtn).not.toBeNull();
    expect(addProviderBtn.disabled).toBe(true);

    // Verify only providers and strategy tabs exist (models and keys tabs cleaned up)
    expect(container.querySelector('[data-testid="tab-providers"]')).not.toBeNull();
    expect(container.querySelector('[data-testid="tab-strategy"]')).not.toBeNull();
    expect(container.querySelector('[data-testid="tab-models"]')).toBeNull();
    expect(container.querySelector('[data-testid="tab-keys"]')).toBeNull();

    // In readonly mode, key deletion and dial-test buttons in ProviderCard are disabled
    const deleteKeyBtn = container.querySelector('[data-testid="delete-key-btn"]') as HTMLButtonElement;
    if (deleteKeyBtn) {
      expect(deleteKeyBtn.disabled).toBe(true);
    }
  });

  it('Flow 2: Key creation displays one-time plaintext modal and destroys it on close', async () => {
    const session = useSessionStore(pinia);
    session.login('sk-admin-token');

    vi.spyOn(adminApi, 'getOverview').mockReturnValue({ send: () => Promise.resolve(mockOverviewWritable) } as any);
    vi.spyOn(adminApi, 'getProviders').mockReturnValue({ send: () => Promise.resolve(mockProviders) } as any);
    vi.spyOn(adminApi, 'getModels').mockReturnValue({ send: () => Promise.resolve(mockModels) } as any);
    vi.spyOn(adminApi, 'getKeys').mockReturnValue({ send: () => Promise.resolve(mockKeys) } as any);

    const mockCreateKeyResp: CreateKeyResponse = {
      id: 'key-new',
      provider: 'openai',
      api_key: 'sk-plaintext-secret-test-value',
      priority: 1,
      weight: 10,
      state: 'active',
      config_version: 11,
    };

    vi.spyOn(adminApi, 'createKey').mockReturnValue({ send: () => Promise.resolve(mockCreateKeyResp) } as any);

    const app = createApp(GovernanceView);
    app.use(router);
    app.use(pinia);
    app.mount(container);

    await nextTick();
    await new Promise((r) => setTimeout(r, 10));

    // In all-in-one provider view, click Add Key button on ProviderCard
    const addKeyBtn = container.querySelector('[data-testid="add-key-btn"]') as HTMLButtonElement;
    expect(addKeyBtn).not.toBeNull();
    expect(addKeyBtn.disabled).toBe(false);
    addKeyBtn.click();
    await nextTick();

    const idInput = container.querySelector('[data-testid="key-id-input"]') as HTMLInputElement;
    const secretInput = container.querySelector('[data-testid="key-secret-input"]') as HTMLInputElement;
    expect(idInput).not.toBeNull();
    expect(secretInput).not.toBeNull();
    idInput.value = 'key-new';
    idInput.dispatchEvent(new Event('input'));
    secretInput.value = 'sk-plaintext-secret-test-value';
    secretInput.dispatchEvent(new Event('input'));

    const submitBtn = container.querySelector('[data-testid="submit-key-btn"]') as HTMLButtonElement;
    submitBtn.click();

    await nextTick();
    await new Promise((r) => setTimeout(r, 20));

    // KeySecretModal must appear with plaintext key (teleported to document.body)
    const plaintextInput = document.body.querySelector('[data-testid="plaintext-key-input"]') as HTMLInputElement;
    expect(plaintextInput).not.toBeNull();
    expect(plaintextInput.value).toBe('sk-plaintext-secret-test-value');

    // Close modal
    const closeModalBtn = document.body.querySelector('[data-testid="close-key-modal-btn"]') as HTMLButtonElement;
    expect(closeModalBtn).not.toBeNull();
    closeModalBtn.click();

    await nextTick();
    // Modal is gone, plaintext input no longer in DOM
    expect(document.body.querySelector('[data-testid="plaintext-key-input"]')).toBeNull();
    app.unmount();
  });

  it('Flow 3: 412 Conflict modal pops up on precondition failure and reloads on refresh', async () => {
    const session = useSessionStore(pinia);
    session.login('sk-admin-token');

    vi.spyOn(adminApi, 'getOverview').mockReturnValue({ send: () => Promise.resolve(mockOverviewWritable) } as any);
    vi.spyOn(adminApi, 'getProviders').mockReturnValue({ send: () => Promise.resolve(mockProviders) } as any);
    vi.spyOn(adminApi, 'getModels').mockReturnValue({ send: () => Promise.resolve(mockModels) } as any);
    vi.spyOn(adminApi, 'getKeys').mockReturnValue({ send: () => Promise.resolve(mockKeys) } as any);

    vi.spyOn(adminApi, 'createProvider').mockReturnValue({
      send: () => Promise.reject(new PreconditionFailedError()),
    } as any);

    const app = createApp(GovernanceView);
    app.use(router);
    app.use(pinia);
    app.mount(container);

    await nextTick();
    await new Promise((r) => setTimeout(r, 10));

    // Open add provider drawer
    const addProviderBtn = container.querySelector('[data-testid="add-provider-btn"]') as HTMLButtonElement;
    addProviderBtn.click();
    await nextTick();

    const nameInput = container.querySelector('[data-testid="provider-name-input"]') as HTMLInputElement;
    const urlInput = container.querySelector('[data-testid="provider-base-url-input"]') as HTMLInputElement;
    nameInput.value = 'deepseek';
    nameInput.dispatchEvent(new Event('input'));
    urlInput.value = 'https://api.deepseek.com/v1';
    urlInput.dispatchEvent(new Event('input'));

    const submitBtn = container.querySelector('[data-testid="submit-provider-btn"]') as HTMLButtonElement;
    submitBtn.click();

    await nextTick();
    await new Promise((r) => setTimeout(r, 20));

    // ConflictModal must be visible (teleported to document.body)
    const refreshBtn = document.body.querySelector('[data-testid="refresh-config-btn"]') as HTMLButtonElement;
    expect(refreshBtn).not.toBeNull();

    // Click refresh
    refreshBtn.click();
    await nextTick();
    await new Promise((r) => setTimeout(r, 10));

    // Conflict modal is dismissed
    expect(document.body.querySelector('[data-testid="refresh-config-btn"]')).toBeNull();
    app.unmount();
  });

  it('Flow 4: Antigravity provider creation via OAuth flow', async () => {
    vi.spyOn(adminApi, 'getOverview').mockReturnValue({
      send: () => Promise.resolve(mockOverviewWritable),
    } as any);
    vi.spyOn(adminApi, 'getProviders').mockReturnValue({
      send: () => Promise.resolve(mockProviders),
    } as any);
    vi.spyOn(adminApi, 'getModels').mockReturnValue({
      send: () => Promise.resolve(mockModels),
    } as any);
    vi.spyOn(adminApi, 'getKeys').mockReturnValue({
      send: () => Promise.resolve(mockKeys),
    } as any);

    const mockAuthUrl = {
      auth_url: 'https://accounts.google.com/o/oauth2/v2/auth?client_id=dummy',
      redirect_uri: 'http://localhost:51121/oauth2callback',
      state: 'state-123',
    };
    const getAuthUrlSpy = vi.spyOn(adminApi, 'getAntigravityAuthUrl').mockReturnValue({
      send: () => Promise.resolve(mockAuthUrl),
    } as any);

    const authorizeSpy = vi.spyOn(adminApi, 'authorizeAntigravity').mockReturnValue({
      send: () => Promise.resolve({
        provider: 'antigravity',
        id: 'ag-test@gmail.com',
        email: 'test@gmail.com',
        config_version: 11,
      }),
    } as any);

    const app = createApp(GovernanceView);
    app.use(router);
    app.use(pinia);
    app.mount(container);

    await nextTick();
    await new Promise((r) => setTimeout(r, 10));

    // 1. Click add provider button
    const addProviderBtn = container.querySelector('[data-testid="add-provider-btn"]') as HTMLButtonElement;
    addProviderBtn.click();
    await nextTick();

    // 2. Switch to Antigravity mode
    const agModeBtn = container.querySelector('[data-testid="mode-antigravity-btn"]') as HTMLButtonElement;
    expect(agModeBtn).not.toBeNull();
    agModeBtn.click();
    await nextTick();
    await new Promise((r) => setTimeout(r, 10));

    expect(getAuthUrlSpy).toHaveBeenCalled();
    // 前端不再硬编码/外传 redirect_uri：由服务端决定回环回调（默认 51121），
    // 换票时优先采用粘贴 URL 中的 redirect_uri。
    expect(getAuthUrlSpy.mock.calls[0]?.[0]).toBeUndefined();

    // 3. Antigravity inputs and smart proxy capsule are rendered
    const proxyCapsule = container.querySelector('[data-testid="proxy-status-capsule"]');
    expect(proxyCapsule).not.toBeNull();

    const codeInput = container.querySelector('[data-testid="ag-code-input"]') as HTMLInputElement;
    expect(codeInput).not.toBeNull();

    // 4. Fill in authorization code / URL
    codeInput.value = 'http://localhost:51121/oauth2callback?code=mock-code-123';
    codeInput.dispatchEvent(new Event('input'));
    await nextTick();

    // 5. Submit Antigravity authorization
    const submitAgBtn = container.querySelector('[data-testid="submit-ag-provider-btn"]') as HTMLButtonElement;
    expect(submitAgBtn).not.toBeNull();
    submitAgBtn.click();
    await nextTick();
    await new Promise((r) => setTimeout(r, 20));

    expect(authorizeSpy).toHaveBeenCalledWith(expect.objectContaining({
      code_or_url: 'http://localhost:51121/oauth2callback?code=mock-code-123',
      provider: 'antigravity',
    }));
    // 载荷不带 redirect_uri：服务端从粘贴 URL 推断并以之为准
    expect(authorizeSpy.mock.calls[0]?.[0]).not.toHaveProperty('redirect_uri');
  });

  it('Flow 5: Antigravity automated OAuth pending-polling seamlessly completes authorization (postMessage channel removed)', async () => {
    vi.spyOn(adminApi, 'getOverview').mockReturnValue({
      send: () => Promise.resolve(mockOverviewWritable),
    } as any);
    vi.spyOn(adminApi, 'getProviders').mockReturnValue({
      send: () => Promise.resolve(mockProviders),
    } as any);
    vi.spyOn(adminApi, 'getModels').mockReturnValue({
      send: () => Promise.resolve(mockModels),
    } as any);
    vi.spyOn(adminApi, 'getKeys').mockReturnValue({
      send: () => Promise.resolve(mockKeys),
    } as any);
    vi.spyOn(adminApi, 'getProxyStatus').mockReturnValue({
      send: () => Promise.resolve({
        available: true,
        proxy_url: 'http://127.0.0.1:8899',
        proxy_type: 'pproxy',
        description: '本地 pproxy 智能出海代理 (127.0.0.1:8899) 运行中',
        latency_ms: 120,
        hint: '已自动接管',
      }),
    } as any);

    vi.spyOn(adminApi, 'getAntigravityAuthUrl').mockReturnValue({
      send: () => Promise.resolve({
        auth_url: 'https://accounts.google.com/o/oauth2/v2/auth?mock=true',
        redirect_uri: 'http://localhost:51121/oauth2callback',
        state: 'auto-test-state-999',
      }),
    } as any);

    const authorizeSpy = vi.spyOn(adminApi, 'authorizeAntigravity').mockReturnValue({
      send: () => Promise.resolve({
        provider: 'antigravity',
        id: 'ag-seamless@gmail.com',
        email: 'seamless@gmail.com',
        config_version: 12,
      }),
    } as any);

    // Mock window.open
    const openSpy = vi.spyOn(window, 'open').mockImplementation(() => null);

    const app = createApp(GovernanceView);
    app.use(router);
    app.use(pinia);
    app.mount(container);

    await nextTick();
    await new Promise((r) => setTimeout(r, 10));

    // Open add provider and switch to Antigravity
    const addProviderBtn = container.querySelector('[data-testid="add-provider-btn"]') as HTMLButtonElement;
    addProviderBtn.click();
    await nextTick();

    const agModeBtn = container.querySelector('[data-testid="mode-antigravity-btn"]') as HTMLButtonElement;
    agModeBtn.click();
    await nextTick();
    await new Promise((r) => setTimeout(r, 10));

    // Click "前往 Google 授权"
    const fetchUrlBtn = container.querySelector('[data-testid="ag-fetch-url-btn"]') as HTMLButtonElement;
    fetchUrlBtn.click();
    await nextTick();
    await new Promise((r) => setTimeout(r, 10));

    expect(openSpy).toHaveBeenCalled();
    // Waiting indicator is visible
    expect(container.querySelector('[data-testid="ag-waiting-indicator"]')).not.toBeNull();

    // Simulate malicious cross-origin postMessage (attack attempt)
    window.dispatchEvent(
      new MessageEvent('message', {
        origin: 'https://malicious-attacker.com',
        data: {
          type: 'antigravity:oauth_callback',
          success: true,
          code: '4/0A-stolen-code',
          state: 'auto-test-state-999',
        },
      })
    );
    await nextTick();
    expect(authorizeSpy).not.toHaveBeenCalled();

    // Simulate state-mismatch postMessage (CSRF attempt)
    window.dispatchEvent(
      new MessageEvent('message', {
        origin: window.location.origin,
        data: {
          type: 'antigravity:oauth_callback',
          success: true,
          code: '4/0A-csrf-code',
          state: 'wrong-state-xyz',
        },
      })
    );
    await nextTick();
    expect(authorizeSpy).not.toHaveBeenCalled();

    // F14: postMessage 通道已随 noopener=yes 移除——恶意/CSRF 消息（上方两个
    // dispatch）在无监听下被忽略，攻击面随通道关闭而消失。合法回调改由服务端
    // pending 轮询回传（轮询周期 1s，45 次上限）。
    vi.spyOn(adminApi, 'getAntigravityPending').mockReturnValue({
      send: () => Promise.resolve({
        ready: true,
        code: '4/0A-poll-seamless-code',
      }),
    } as any);

    // 等待首轮 pending 探测（1000ms 间隔）触发自动授权
    await new Promise((r) => setTimeout(r, 1150));
    await nextTick();

    // Verify authorizeAntigravity was automatically triggered via polling, no manual input!
    expect(authorizeSpy).toHaveBeenCalledWith(expect.objectContaining({
      code_or_url: '4/0A-poll-seamless-code',
      provider: 'antigravity',
      state: 'auto-test-state-999',
    }));

    openSpy.mockRestore();

  });

  it('Flow 6: Antigravity clipboard auto-detection on window focus triggers authorization', async () => {
    const container = document.createElement('div');
    document.body.appendChild(container);

    vi.spyOn(adminApi, 'getOverview').mockReturnValue({
      send: () => Promise.resolve(mockOverviewWritable),
    } as any);
    vi.spyOn(adminApi, 'getProviders').mockReturnValue({
      send: () => Promise.resolve(mockProviders),
    } as any);
    vi.spyOn(adminApi, 'getModels').mockReturnValue({
      send: () => Promise.resolve(mockModels),
    } as any);
    vi.spyOn(adminApi, 'getKeys').mockReturnValue({
      send: () => Promise.resolve(mockKeys),
    } as any);
    vi.spyOn(adminApi, 'getProxyStatus').mockReturnValue({
      send: () => Promise.resolve({
        available: true,
        proxy_url: 'http://127.0.0.1:8899',
        proxy_type: 'pproxy',
        description: '本地 pproxy 智能出海代理 (127.0.0.1:8899) 运行中',
        latency_ms: 120,
        hint: '已自动接管',
      }),
    } as any);

    const getAuthUrlSpy = vi.spyOn(adminApi, 'getAntigravityAuthUrl').mockReturnValue({
      send: () => Promise.resolve({
        auth_url: 'https://accounts.google.com/o/oauth2/v2/auth?state=auto-test-state-focus',
        redirect_uri: 'http://localhost:51121/oauth2callback',
        state: 'auto-test-state-focus',
      }),
    } as any);

    const authorizeSpy = vi.spyOn(adminApi, 'authorizeAntigravity').mockReturnValue({
      send: () => Promise.resolve({
        provider: 'antigravity',
        id: 'ag-focus@gmail.com',
        email: 'focus@gmail.com',
        config_version: 13,
      }),
    } as any);

    const openSpy = vi.spyOn(window, 'open').mockImplementation(() => null);

    const app = createApp(GovernanceView);
    app.use(router);
    app.use(pinia);
    app.mount(container);

    await nextTick();
    await new Promise((r) => setTimeout(r, 10));

    // Open Add Provider & switch to Antigravity mode
    const addBtn = container.querySelector('[data-testid="add-provider-btn"]') as HTMLButtonElement;
    addBtn.click();
    await nextTick();

    const agModeBtn = container.querySelector('[data-testid="mode-antigravity-btn"]') as HTMLButtonElement;
    agModeBtn.click();
    await nextTick();
    await new Promise((r) => setTimeout(r, 10));

    const fetchUrlBtn = container.querySelector('[data-testid="ag-fetch-url-btn"]') as HTMLButtonElement;
    fetchUrlBtn.click();
    await nextTick();
    await new Promise((r) => setTimeout(r, 10));

    expect(container.querySelector('[data-testid="ag-waiting-indicator"]')).not.toBeNull();

    // Mock navigator.clipboard.readText before mounting or focus
    Object.defineProperty(window.navigator, 'clipboard', {
      value: {
        readText: vi.fn().mockResolvedValue('http://localhost:51121/oauth2callback?code=4/0A-auto-clipboard-code&state=auto-test-state-focus'),
      },
      writable: true,
      configurable: true,
    });

    // Simulate user switching back to window
    window.dispatchEvent(new Event('focus'));
    await nextTick();
    await new Promise((r) => setTimeout(r, 100));

    expect(authorizeSpy).toHaveBeenCalledWith(expect.objectContaining({
      code_or_url: 'http://localhost:51121/oauth2callback?code=4/0A-auto-clipboard-code&state=auto-test-state-focus',
      provider: 'antigravity',
    }));

    openSpy.mockRestore();
    getAuthUrlSpy.mockRestore();
    authorizeSpy.mockRestore();
    app.unmount();
    container.remove();
  });

  it('Flow 6b: Reauthorize a disabled Antigravity key from the key row', async () => {
    const container = document.createElement('div');
    document.body.appendChild(container);

    const agProvider: ProviderView = {
      name: 'antigravity',
      base_url: 'https://daily-cloudcode-pa.googleapis.com',
      default_model: 'claude-sonnet-4-6',
      strategy: 'priority',
      billing_mode: 'metered',
      input_price: 0,
      cached_price: 0,
      output_price: 0,
      models: 1,
      default_protocol: 'antigravity',
    };
    const disabledKey: KeyView = {
      id: 'ag-burned@gmail.com',
      provider: 'antigravity',
      masked_key: 'sk-proj-****',
      priority: 1,
      weight: 10,
      state: 'disabled',
      disabled_reason: 'OAuth refresh rejected (400 Bad Request): invalid_grant',
    };

    vi.spyOn(adminApi, 'getOverview').mockReturnValue({
      send: () => Promise.resolve(mockOverviewWritable),
    } as any);
    vi.spyOn(adminApi, 'getProviders').mockReturnValue({
      send: () => Promise.resolve([agProvider]),
    } as any);
    vi.spyOn(adminApi, 'getModels').mockReturnValue({
      send: () => Promise.resolve(mockModels),
    } as any);
    vi.spyOn(adminApi, 'getKeys').mockReturnValue({
      send: () => Promise.resolve([disabledKey]),
    } as any);
    vi.spyOn(adminApi, 'getProxyStatus').mockReturnValue({
      send: () => Promise.resolve({
        available: true,
        proxy_url: 'http://127.0.0.1:8899',
        proxy_type: 'pproxy',
        description: '本地 pproxy 智能出海代理 (127.0.0.1:8899) 运行中',
        latency_ms: 120,
        hint: '已自动接管',
      }),
    } as any);
    vi.spyOn(adminApi, 'getAntigravityAuthUrl').mockReturnValue({
      send: () => Promise.resolve({
        auth_url: 'https://accounts.google.com/o/oauth2/v2/auth?state=reauth-state',
        redirect_uri: 'http://localhost:51121/oauth2callback',
        state: 'reauth-state',
      }),
    } as any);
    const authorizeSpy = vi.spyOn(adminApi, 'authorizeAntigravity').mockReturnValue({
      send: () => Promise.resolve({
        provider: 'antigravity',
        id: 'ag-burned@gmail.com',
        email: 'burned@gmail.com',
        config_version: 14,
      }),
    } as any);

    const app = createApp(GovernanceView);
    app.use(router);
    app.use(pinia);
    app.mount(container);

    await nextTick();
    await new Promise((r) => setTimeout(r, 10));

    // The disabled key row exposes a reauthorize button
    const reauthBtn = container.querySelector('[data-testid="reauthorize-key-ag-burned@gmail.com"]') as HTMLElement;
    expect(reauthBtn).not.toBeNull();
    reauthBtn.click();
    await nextTick();
    await new Promise((r) => setTimeout(r, 10));

    // Reauthorize banner is shown with the locked target key id
    expect(container.querySelector('[data-testid="reauthorize-banner"]')).not.toBeNull();
    expect(container.textContent).toContain('ag-burned@gmail.com');

    // Key id input is pre-filled and locked
    const idInput = container.querySelector('[data-testid="ag-custom-id-input"]') as HTMLInputElement;
    expect(idInput).not.toBeNull();
    expect(idInput.value).toBe('ag-burned@gmail.com');
    expect(idInput.disabled).toBe(true);

    // Fill the OAuth code and submit
    const codeInput = container.querySelector('[data-testid="ag-code-input"]') as HTMLInputElement;
    codeInput.value = 'http://localhost:51121/oauth2callback?code=4/0A-reauth-code';
    codeInput.dispatchEvent(new Event('input'));
    await nextTick();

    const submitBtn = container.querySelector('[data-testid="submit-ag-provider-btn"]') as HTMLButtonElement;
    submitBtn.click();
    await nextTick();
    await new Promise((r) => setTimeout(r, 20));

    expect(authorizeSpy).toHaveBeenCalledWith(expect.objectContaining({
      code_or_url: 'http://localhost:51121/oauth2callback?code=4/0A-reauth-code',
      provider: 'antigravity',
      id: 'ag-burned@gmail.com',
    }));

    app.unmount();
    container.remove();
  });

  it('Flow 7: No background auto-sync polling (风控：页面静置不产生请求)', async () => {
    vi.useFakeTimers();
    const container = document.createElement('div');
    document.body.appendChild(container);

    const overviewSpy = vi.spyOn(adminApi, 'getOverview').mockReturnValue({
      send: () => Promise.resolve(mockOverviewWritable),
    } as any);
    vi.spyOn(adminApi, 'getProviders').mockReturnValue({
      send: () => Promise.resolve(mockProviders),
    } as any);
    vi.spyOn(adminApi, 'getModels').mockReturnValue({
      send: () => Promise.resolve(mockModels),
    } as any);
    vi.spyOn(adminApi, 'getKeys').mockReturnValue({
      send: () => Promise.resolve(mockKeys),
    } as any);

    const app = createApp(GovernanceView);
    app.use(router);
    app.use(pinia);
    app.mount(container);

    await nextTick();
    expect(overviewSpy).toHaveBeenCalledTimes(1);

    // 前进 60s：无任何自动轮询，overview 不再被调用（冷却到期走本地倒计时+30s防抖单次对齐）
    vi.advanceTimersByTime(60000);
    await nextTick();

    expect(overviewSpy).toHaveBeenCalledTimes(1);

    app.unmount();
    container.remove();
    vi.useRealTimers();
  });

  it('Flow 8: Cooldown-expired event triggers refreshSilent with 30s debouncing guard', async () => {
    vi.useFakeTimers();
    const container = document.createElement('div');
    document.body.appendChild(container);

    const coolingKey: KeyView = {
      id: 'ag-cool-1',
      provider: 'antigravity',
      masked_key: 'ya29.***',
      state: 'cooling_down',
      priority: 1,
      weight: 10,
      cooldown_remaining_secs: 1,
      cooldown_reset_at: new Date(Date.now() + 1000).toISOString(),
    };

    const overviewSpy = vi.spyOn(adminApi, 'getOverview').mockReturnValue({
      send: () => Promise.resolve(mockOverviewWritable),
    } as any);
    vi.spyOn(adminApi, 'getProviders').mockReturnValue({
      send: () => Promise.resolve([{ name: 'antigravity', default_protocol: 'antigravity' } as any]),
    } as any);
    vi.spyOn(adminApi, 'getModels').mockReturnValue({ send: () => Promise.resolve([]) } as any);
    vi.spyOn(adminApi, 'getKeys').mockReturnValue({ send: () => Promise.resolve([coolingKey]) } as any);

    const app = createApp(GovernanceView);
    app.use(router);
    app.use(pinia);
    app.mount(container);
    await vi.advanceTimersByTimeAsync(50);
    await nextTick();

    expect(overviewSpy).toHaveBeenCalledTimes(1);

    // 1s reaches 0: triggers cooldown-expired -> refreshSilent (calls overview 2nd time)
    await vi.advanceTimersByTimeAsync(1050);
    await nextTick();
    expect(overviewSpy).toHaveBeenCalledTimes(2);

    // Another event within 30s window (e.g. at 5s) must be throttled by 30s guard
    await vi.advanceTimersByTimeAsync(5000);
    await nextTick();
    expect(overviewSpy).toHaveBeenCalledTimes(2);

    app.unmount();
    container.remove();
    vi.useRealTimers();
  });
});

// ---------------------------------------------------------------------------
// Regression: provider creation must send a backend-valid billing_mode.
// Previously the form hardcoded `billing_mode: 'token'` (an auth-mode value),
// so every console-side provider creation failed with
// "无效的计费模式 'token': 仅支持 metered, plan, free".
// ---------------------------------------------------------------------------
describe('GovernanceView provider billing_mode regression', () => {
  let router: ReturnType<typeof createRouter>;
  let pinia: ReturnType<typeof createPinia>;
  let container: HTMLDivElement;

  beforeEach(() => {
    pinia = createPinia();
    setActivePinia(pinia);
    router = createRouter({ history: createMemoryHistory(), routes: [{ path: '/', component: { template: '<div/>' } }] });
    container = document.createElement('div');
    document.body.appendChild(container);
  });

  afterEach(() => {
    container.remove();
  });

  const overviewWritable: OverviewView = {
    version: '0.2.43',
    bind: '127.0.0.1:8080',
    auth_mode: 'token',
    providers: 0,
    keys: 0,
    keys_active: 0,
    hot_reload_ms: 500,
    admin_write_enabled: true,
    config_version: 12,
  };
  const noProviders: ProviderView[] = [];

  it('submits metered by default and honours a plan selection', async () => {
    const session = useSessionStore(pinia);
    session.login('sk-admin-token');
    vi.spyOn(adminApi, 'getOverview').mockReturnValue({ send: () => Promise.resolve(overviewWritable) } as any);
    vi.spyOn(adminApi, 'getProviders').mockReturnValue({ send: () => Promise.resolve(noProviders) } as any);
    vi.spyOn(adminApi, 'getModels').mockReturnValue({ send: () => Promise.resolve([]) } as any);
    vi.spyOn(adminApi, 'getKeys').mockReturnValue({ send: () => Promise.resolve([]) } as any);
    const createSpy = vi.spyOn(adminApi, 'createProvider').mockReturnValue({
      send: () => Promise.resolve({ name: 'my-vendor' }),
    } as any);

    const app = createApp(GovernanceView);
    app.use(router);
    app.use(pinia);
    app.mount(container);
    await nextTick();
    await new Promise((r) => setTimeout(r, 10));

    (container.querySelector('[data-testid="add-provider-btn"]') as HTMLButtonElement).click();
    await nextTick();

    const nameInput = container.querySelector('[data-testid="provider-name-input"]') as HTMLInputElement;
    const urlInput = container.querySelector('[data-testid="provider-base-url-input"]') as HTMLInputElement;
    nameInput.value = 'my-vendor';
    nameInput.dispatchEvent(new Event('input'));
    urlInput.value = 'https://api.example.com/v1';
    urlInput.dispatchEvent(new Event('input'));

    const billing = container.querySelector('[data-testid="provider-billing-mode-select"]') as HTMLSelectElement;
    expect(billing).not.toBeNull();
    // The default value must already be backend-valid.
    expect(['metered', 'plan', 'free']).toContain(billing.value);
    expect(billing.value).toBe('metered');

    // A non-default choice must be forwarded verbatim.
    billing.value = 'plan';
    billing.dispatchEvent(new Event('change'));
    await nextTick();

    (container.querySelector('[data-testid="submit-provider-btn"]') as HTMLButtonElement).click();
    await nextTick();
    await new Promise((r) => setTimeout(r, 20));

    expect(createSpy).toHaveBeenCalled();
    const payload = createSpy.mock.calls[0][0] as { billing_mode?: string; name?: string };
    expect(['metered', 'plan', 'free']).toContain(payload.billing_mode);
    expect(payload.billing_mode).toBe('plan');
    expect(payload.name).toBe('my-vendor');
    app.unmount();
  });
});


describe('GovernanceView Stage 3 L1 Hotspot Summary Strip & Alert Filter', () => {
  let router: ReturnType<typeof createRouter>;
  let pinia: ReturnType<typeof createPinia>;
  let container: HTMLDivElement;

  beforeEach(() => {
    pinia = createPinia();
    setActivePinia(pinia);
    router = createRouter({ history: createMemoryHistory(), routes: [{ path: '/', component: { template: '<div/>' } }] });
    container = document.createElement('div');
    document.body.appendChild(container);
  });

  afterEach(() => {
    vi.restoreAllMocks();
    container.remove();
  });

  it('renders L1 hotspot summary strip and filters providers by alert keys with aria-pressed', async () => {
    const session = useSessionStore(pinia);
    session.login('sk-admin-token');

    vi.spyOn(adminApi, 'getOverview').mockReturnValue({
      send: () => Promise.resolve({
        version: '0.2.43',
        bind: '127.0.0.1:8080',
        auth_mode: 'token',
        providers: 2,
        keys: 2,
        keys_active: 1,
        hot_reload_ms: 500,
        admin_write_enabled: true,
        config_version: 15,
      }),
    } as any);
    vi.spyOn(adminApi, 'getProviders').mockReturnValue({
      send: () => Promise.resolve([
        { name: 'healthy-p', base_url: 'https://a.example/v1', default_model: 'm1', strategy: 'priority', billing_mode: 'metered', input_price: 0, cached_price: 0, output_price: 0, models: 1 },
        { name: 'alert-p', base_url: 'https://b.example/v1', default_model: 'm2', strategy: 'priority', billing_mode: 'metered', input_price: 0, cached_price: 0, output_price: 0, models: 1 },
      ]),
    } as any);
    vi.spyOn(adminApi, 'getModels').mockReturnValue({ send: () => Promise.resolve([]) } as any);
    vi.spyOn(adminApi, 'getKeys').mockReturnValue({
      send: () => Promise.resolve([
        { id: 'k1', provider: 'healthy-p', masked_key: 'sk-1***', priority: 1, weight: 10, state: 'active' },
        { id: 'k2', provider: 'alert-p', masked_key: 'sk-2***', priority: 1, weight: 10, state: 'cooling_down' },
      ]),
    } as any);

    const app = createApp(GovernanceView);
    app.use(router);
    app.use(pinia);
    app.mount(container);
    await nextTick();
    await new Promise((r) => setTimeout(r, 20));

    const strip = container.querySelector('[data-testid="hotspot-summary-strip"]');
    expect(strip).not.toBeNull();
    expect(strip?.textContent).toContain('1 密钥异常');

    // Initially both providers are shown
    expect(container.querySelectorAll('[data-testid="provider-row"]').length).toBe(2);

    // Click alert filter button
    const filterBtn = container.querySelector('[data-testid="filter-alerts-btn"]') as HTMLButtonElement;
    expect(filterBtn).not.toBeNull();
    expect(filterBtn.getAttribute('aria-pressed')).toBe('false');
    filterBtn.click();
    await nextTick();

    expect(filterBtn.getAttribute('aria-pressed')).toBe('true');
    const filteredRows = container.querySelectorAll('[data-testid="provider-row"]');
    expect(filteredRows.length).toBe(1);
    expect(filteredRows[0].textContent).toContain('alert-p');

    app.unmount();
  });
});
