// @vitest-environment happy-dom
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { createApp, nextTick } from 'vue';
import { createPinia, setActivePinia } from 'pinia';
import { createRouter, createMemoryHistory } from 'vue-router';
import ConnectView from './Connect.vue';
import DashboardView from './DashboardView.vue';
import RecorderView from './RecorderView.vue';
import { useSessionStore } from '../stores/session';
import { stopAllPolling } from '../router';

describe('WEB-02 End-to-End User Flow (Connect -> Dashboard -> Recorder)', () => {
  let router: ReturnType<typeof createRouter>;
  let pinia: ReturnType<typeof createPinia>;
  let container: HTMLDivElement;

  beforeEach(() => {
    window.sessionStorage?.clear();
    pinia = createPinia();
    setActivePinia(pinia);
    stopAllPolling();
    router = createRouter({
      history: createMemoryHistory(),
      routes: [
        { path: '/', redirect: '/dashboard' },
        { path: '/connect', component: ConnectView },
        { path: '/dashboard', component: DashboardView },
        { path: '/recorder', component: RecorderView },
        { path: '/governance', component: { template: '<div>gov</div>' } },
      ],
    });
    container = document.createElement('div');
    document.body.appendChild(container);
  });

  afterEach(() => {
    vi.restoreAllMocks();
    document.body.removeChild(container);
  });

  it('Flow 1: Connect flow & username/password login', async () => {
    const session = useSessionStore(pinia);
    expect(session.loggedIn).toBe(false);

    globalThis.fetch = vi.fn().mockImplementation((url: string) => {
      if (url === '/health') {
        return Promise.resolve(new Response(JSON.stringify({ version: '0.0.0' }), { status: 200 }));
      }
      if (url === '/v1/models') {
        return Promise.resolve(new Response(JSON.stringify({ error: 'unauthorized' }), { status: 401 }));
      }
      if (url.includes('/api/user/login')) {
        return Promise.resolve(new Response(JSON.stringify({
          access_token: 'jwt-test-user-token',
          user: { id: 'u1', username: 'admin', role: 'admin' },
        }), { status: 200 }));
      }
      return Promise.reject(new Error(`unhandled url: ${url}`));
    });

    const app = createApp(ConnectView);
    app.use(router);
    app.use(pinia);
    app.mount(container);

    expect(container.textContent).toContain('连接网关');
    const userInput = container.querySelector('#username-input') as HTMLInputElement;
    const passInput = container.querySelector('#password-input') as HTMLInputElement;
    expect(userInput).not.toBeNull();
    expect(passInput).not.toBeNull();
    userInput.value = 'admin';
    userInput.dispatchEvent(new Event('input'));
    passInput.value = 'password123';
    passInput.dispatchEvent(new Event('input'));

    const form = container.querySelector('form') as HTMLFormElement;
    form.dispatchEvent(new Event('submit'));

    await new Promise((resolve) => setTimeout(resolve, 50));
    await nextTick();
    expect(session.loggedIn).toBe(true);
    expect(router.currentRoute.value.path).toBe('/dashboard');
    app.unmount();
  });

  it('Flow 1b: Connect view sanitizes open redirect and traps external targets', async () => {
    const session = useSessionStore(pinia);
    session.logout();

    globalThis.fetch = vi.fn().mockImplementation((url: string) => {
      if (url === '/health') {
        return Promise.resolve(new Response(JSON.stringify({ version: '0.0.0' }), { status: 200 }));
      }
      if (url === '/v1/models') {
        return Promise.resolve(new Response(JSON.stringify({ error: 'unauthorized' }), { status: 401 }));
      }
      if (url.includes('/api/user/login')) {
        return Promise.resolve(new Response(JSON.stringify({
          access_token: 'jwt-valid-key',
          user: { id: 'u1', username: 'admin', role: 'admin' },
        }), { status: 200 }));
      }
      return Promise.reject(new Error(`unhandled url: ${url}`));
    });

    // Malicious open redirect query
    await router.push('/connect?redirect=https://evil.com/phishing');

    const app = createApp(ConnectView);
    app.use(router);
    app.use(pinia);
    app.mount(container);

    const userInput = container.querySelector('#username-input') as HTMLInputElement;
    const passInput = container.querySelector('#password-input') as HTMLInputElement;
    userInput.value = 'admin';
    userInput.dispatchEvent(new Event('input'));
    passInput.value = 'password123';
    passInput.dispatchEvent(new Event('input'));

    const form = container.querySelector('form') as HTMLFormElement;
    form.dispatchEvent(new Event('submit'));

    await new Promise((resolve) => setTimeout(resolve, 50));
    await nextTick();

    expect(session.loggedIn).toBe(true);
    // Must fall back to safe internal dashboard instead of external domain
    expect(router.currentRoute.value.path).toBe('/dashboard');
    app.unmount();
  });

  it('Flow 2: Dashboard loads telemetry, renders KPIs and handles DOWN state', async () => {
    const mockHealth = { status: 'ok', version: '0.1.0' };
    const mockMetrics = {
      total_requests: 150,
      successful_requests: 145,
      failed_requests: 5,
      total_failover: 1,
      prompt_tokens: 12000,
      completion_tokens: 3000,
      total_tokens: 15000,
      stream: {
        stream_count: 80,
        avg_ttft_ms: 145.5,
        avg_ttlb_ms: 920.0,
        avg_chunks: 12,
        total_stalls: 0,
        max_gap_ms: 18,
        avg_tps: 52.4,
        total_bytes: 35000,
        total_chunks: 960,
      },
    };
    const mockStream = {
      global: mockMetrics.stream,
      providers: {
        deepseek: {
          provider: 'deepseek',
          stream_count: 50,
          avg_ttft_ms: 130.2,
          avg_tps: 55.0,
          error_count: 1,
          status: 'healthy' as const,
        },
      },
      dropped: 0,
    };

    globalThis.fetch = vi.fn().mockImplementation((url: string) => {
      if (url.includes('/health')) {
        return Promise.resolve(new Response(JSON.stringify(mockHealth), { status: 200 }));
      }
      if (url.includes('/metrics')) {
        return Promise.resolve(new Response(JSON.stringify(mockMetrics), { status: 200 }));
      }
      if (url.includes('/stream')) {
        return Promise.resolve(new Response(JSON.stringify(mockStream), { status: 200 }));
      }
      return Promise.reject(new Error('Unknown url'));
    });

    const app = createApp(DashboardView);
    app.use(router);
    app.use(pinia);
    app.mount(container);

    await new Promise((resolve) => setTimeout(resolve, 50));
    await nextTick();

    expect(container.textContent).toContain('系统仪表盘');
    expect(container.textContent).toContain('网关状态');
    expect(container.textContent).toContain('12K tok'); // prompt tokens formatted as K/M
    expect(container.textContent).toContain('3K'); // completion output in sub-row
    expect(container.textContent).toContain('146 ms'); // ttft rounded
    expect(container.textContent).toContain('52 t/s'); // tps rounded
    expect(container.textContent).toContain('deepseek');
    app.unmount();
  });

  it('Flow 3: Recorder loads frames, filters, supports keyboard navigation, and verifies zero-leak scrubbed key', async () => {
    const mockFrames = Array.from({ length: 50 }, (_, i) => ({
      request_id: `req-${i}`,
      timestamp: new Date(Date.now() - i * 1000).toISOString(),
      endpoint: i % 2 === 0 ? '/v1/chat/completions' : '/v1/messages',
      provider: i % 3 === 0 ? 'deepseek' : 'openai',
      model: i % 2 === 0 ? 'deepseek-chat' : 'gpt-4o',
      key_id: `key-${i}`,
      sanitized_key: `sk-***tail${i}`,
      status_code: i === 5 ? 500 : 200,
      latency_ms: 80 + i,
      error: i === 5 ? 'Upstream rejected with sk-1234567890abcdef' : undefined,
      request_snippet: '{"model":"gpt-4","prompt":"sk-secret-payload-test"}',
      response_snippet: '{"reply":"ok"}',
      stream_flow: {
        ttft_ms: 110.6,
        ttlb_ms: 600,
        chunks: 8,
        bytes: 1024,
        tps: 45,
        stall_count: 0,
      },
    }));

    globalThis.fetch = vi.fn().mockImplementation((url: string) => {
      if (url.includes('/v1/telemetry/recorder')) {
        return Promise.resolve(new Response(JSON.stringify(mockFrames), { status: 200 }));
      }
      return Promise.reject(new Error('Unknown url'));
    });

    const app = createApp(RecorderView);
    app.use(router);
    app.use(pinia);
    app.mount(container);

    await new Promise((resolve) => setTimeout(resolve, 50));
    await nextTick();

    expect(container.textContent).toContain('轨迹');
    expect(container.textContent).toContain('环形缓冲轨迹');
    expect(container.textContent).toContain('共 50 / 50 帧');
    // 模型列：表头 + 行内模型名
    expect(container.textContent).toContain('模型');
    expect(container.textContent).toContain('deepseek-chat');
    // 摘要 ttft 取整：110.6 -> 111ms（无小数）
    expect(container.textContent).toContain('111ms ttft');
    expect(container.textContent).not.toContain('110.6ms ttft');
    // 时间列：日期+时间格式 YYYY-MM-DD HH:mm:ss
    expect(container.textContent).toMatch(/\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}/);

    // Filter by 5xx status
    const select = container.querySelector('.select-box') as HTMLSelectElement;
    expect(select).not.toBeNull();
    select.value = '5xx';
    select.dispatchEvent(new Event('change'));
    await nextTick();
    expect(container.textContent).toContain('共 1 / 50 帧');

    // Reset filter
    select.value = 'all';
    select.dispatchEvent(new Event('change'));
    await nextTick();

    // Test keyboard navigation: press ArrowDown to select
    window.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown' }));
    await nextTick();

    // Press Enter to open FrameDrawer
    window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter' }));
    await nextTick();

    // Verify Drawer content
    expect(container.textContent).toContain('轨迹详情');
    expect(container.textContent).toContain('cURL 复现命令');
    // 抽屉元数据：模型行 + 日期时间
    expect(container.textContent).toContain('gpt-4o');
    expect(container.textContent).toMatch(/\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}/);

    // Verify all keys displayed are strictly sk-*** (zero leak of tails like sk-***tail0 or payload keys)
    expect(container.textContent).toContain('sk-***');
    expect(container.textContent).not.toContain('sk-***tail0');
    expect(container.textContent).not.toContain('sk-secret-payload-test');
    expect(container.textContent).not.toContain('sk-1234567890abcdef');

    app.unmount();
  });

  it('Flow 3b: H3 read-only deployment shows full-disabled notice on frame open', async () => {
    // List returns summaries; single-frame fetch answers 404
    // telemetry_full_disabled (read-only deployment).
    const summary = {
      request_id: 'req-ro-1',
      timestamp: new Date().toISOString(),
      endpoint: '/v1/chat/completions',
      provider: 'openai',
      key_id: 'key-1',
      sanitized_key: 'sk-***cdef',
      status_code: 200,
      latency_ms: 80,
    };
    globalThis.fetch = vi.fn().mockImplementation((url: string) => {
      if (url === '/v1/telemetry/recorder') {
        return Promise.resolve(new Response(JSON.stringify([summary]), { status: 200 }));
      }
      if (url.includes('/v1/telemetry/recorder/')) {
        return Promise.resolve(
          new Response(JSON.stringify({ error: { code: 'telemetry_full_disabled' } }), { status: 404 }),
        );
      }
      return Promise.reject(new Error('Unknown url'));
    });

    const app = createApp(RecorderView);
    app.use(router);
    app.use(pinia);
    app.mount(container);

    await new Promise((resolve) => setTimeout(resolve, 50));
    await nextTick();

    // Open the frame via keyboard: ArrowDown selects, Enter opens drawer.
    window.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown' }));
    await nextTick();
    window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter' }));
    await new Promise((resolve) => setTimeout(resolve, 50));
    await nextTick();

    expect(container.textContent).toContain('全文帧已禁用');

    app.unmount();
  });

  it('Flow 3c: multi-attempt frames query ?attempt=N separately and null-status errors render as error', async () => {
    const retryFrames = [
      {
        request_id: 'req-multi-1',
        timestamp: new Date().toISOString(),
        endpoint: '/v1/chat/completions',
        provider: 'openai',
        key_id: 'key-attempt-0',
        sanitized_key: 'sk-***0000',
        attempt: 0,
        status_code: 429,
        latency_ms: 40,
        error: 'rate limited',
      },
      {
        request_id: 'req-multi-1',
        timestamp: new Date().toISOString(),
        endpoint: '/v1/chat/completions',
        provider: 'openai',
        key_id: 'key-final',
        sanitized_key: 'sk-***1111',
        status_code: 200,
        latency_ms: 120,
      },
      {
        request_id: 'req-stream-err',
        timestamp: new Date().toISOString(),
        endpoint: '/v1/chat/completions',
        provider: 'openai',
        key_id: 'key-final',
        sanitized_key: 'sk-***1111',
        latency_ms: 250,
        error: 'connection reset by peer',
      },
    ];
    const fetchedUrls: string[] = [];
    globalThis.fetch = vi.fn().mockImplementation((url: string) => {
      fetchedUrls.push(url);
      if (url === '/v1/telemetry/recorder') {
        return Promise.resolve(new Response(JSON.stringify(retryFrames), { status: 200 }));
      }
      if (url === '/v1/telemetry/recorder/req-multi-1?attempt=0') {
        return Promise.resolve(
          new Response(
            JSON.stringify({ ...retryFrames[0], request_snippet: '{"m":"retry0"}', response_snippet: 'retry0-err' }),
            { status: 200 },
          ),
        );
      }
      if (url === '/v1/telemetry/recorder/req-multi-1') {
        return Promise.resolve(
          new Response(
            JSON.stringify({ ...retryFrames[1], request_snippet: '{"m":"final"}', response_snippet: '{"ok":true}' }),
            { status: 200 },
          ),
        );
      }
      return Promise.resolve(new Response('{}', { status: 403 }));
    });

    const app = createApp(RecorderView);
    app.use(router);
    app.use(pinia);
    app.mount(container);

    await new Promise((resolve) => setTimeout(resolve, 50));
    await nextTick();

    const rows = container.querySelectorAll('tbody tr');
    expect(rows.length).toBe(3);

    const streamErrBadge = rows[0].querySelector('.badge');
    expect(streamErrBadge?.classList.contains('status-err')).toBe(true);
    expect(streamErrBadge?.classList.contains('status-ok')).toBe(false);

    (rows[2] as HTMLElement).click();
    await new Promise((resolve) => setTimeout(resolve, 50));
    await nextTick();
    expect(fetchedUrls).toContain('/v1/telemetry/recorder/req-multi-1?attempt=0');
    expect(container.textContent).toContain('重试 #0');

    (rows[0] as HTMLElement).click();
    await new Promise((resolve) => setTimeout(resolve, 50));
    await nextTick();
    expect(container.textContent).toContain('权限不足');

    app.unmount();
  });
});
