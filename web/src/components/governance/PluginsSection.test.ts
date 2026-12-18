// @vitest-environment happy-dom
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { createApp, nextTick } from 'vue';
import PluginsSection from './PluginsSection.vue';
import type { AdminPluginView, PluginHealthView } from '../../types/admin';

const mockGetPlugins = vi.fn();
const mockRegisterPlugin = vi.fn();
const mockTogglePlugin = vi.fn();
const mockDeletePlugin = vi.fn();
const mockProbePluginHealth = vi.fn();

vi.mock('../../lib/adminApi', () => ({
  adminApi: {
    getPlugins: () => ({ send: mockGetPlugins }),
    registerPlugin: (payload: unknown) => ({ send: () => mockRegisterPlugin(payload) }),
    togglePlugin: (id: string, payload: unknown) => ({ send: () => mockTogglePlugin(id, payload) }),
    deletePlugin: (id: string) => ({ send: () => mockDeletePlugin(id) }),
    probePluginHealth: (id: string) => ({ send: () => mockProbePluginHealth(id) }),
  },
}));

const BUILTIN_PLUGIN: AdminPluginView = {
  manifest: {
    id: 'antigravity',
    display_name: 'Antigravity OAuth',
    version: '1.0.0',
    api_version: '1.0',
    kind: 'builtin',
    description: 'Built-in Google Cloud Code Assist OAuth & quota probe',
    capabilities: ['auth', 'quota_probe'],
    default_protocol: 'antigravity',
    supports_data_plane: false,
  },
  enabled: true,
  config_schema: {
    type: 'object',
    'x-order': ['project_id', 'probe_interval_secs'],
    properties: {
      project_id: { type: 'string', title: 'Project ID', 'x-tier': 'hot' },
      probe_interval_secs: { type: 'integer', title: 'Probe Interval', 'x-tier': 'cold', default: 60 },
    },
  },
};

const SIDECAR_PLUGIN: AdminPluginView = {
  manifest: {
    id: 'demo-sidecar',
    display_name: 'Demo Node Sidecar',
    version: '0.1.0',
    api_version: '1.0',
    kind: 'external_sidecar',
    description: 'External sidecar for custom quota & egress',
    capabilities: ['quota_probe', 'egress_proxy'],
    supports_data_plane: false,
  },
  enabled: true,
  endpoint: 'http://127.0.0.1:9101',
  config_schema: {
    type: 'object',
    properties: {},
  },
};

async function flush() {
  await Promise.resolve();
  await Promise.resolve();
  await nextTick();
  await nextTick();
}

function mountSection(props: Record<string, unknown>) {
  const container = document.createElement('div');
  document.body.appendChild(container);
  const app = createApp(PluginsSection, props);
  app.mount(container);
  return {
    container,
    unmount() {
      app.unmount();
      container.remove();
    },
  };
}

describe('PluginsSection (Stage 4 plugin management UI)', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockGetPlugins.mockResolvedValue({ plugins: [BUILTIN_PLUGIN, SIDECAR_PLUGIN] });
  });

  it('loads and displays built-in and external sidecar plugins with accessible delete label and zero drawers', async () => {
    const { container, unmount } = mountSection({ adminWriteEnabled: true });
    await flush();

    expect(container.querySelector('[data-testid="plugin-card-antigravity"]')).not.toBeNull();
    expect(container.querySelector('[data-testid="plugin-card-demo-sidecar"]')).not.toBeNull();
    expect(
      container.querySelector('[data-testid="plugin-endpoint-demo-sidecar"]')?.textContent?.trim(),
    ).toBe('http://127.0.0.1:9101');
    // Built-in plugin cannot be deleted
    expect(container.querySelector('[data-testid="plugin-delete-btn-antigravity"]')).toBeNull();
    // External sidecar delete button has accessible aria-label
    const deleteBtn = container.querySelector('[data-testid="plugin-delete-btn-demo-sidecar"]');
    expect(deleteBtn).not.toBeNull();
    expect(deleteBtn?.getAttribute('aria-label')).toContain('Demo Node Sidecar');
    // WEB-07: zero drawers
    expect(container.querySelector('.drawer-panel')).toBeNull();

    unmount();
  });

  it('validates sidecar endpoint URL (rejects non-http, userinfo, query) and clears secret on collapse/submit', async () => {
    const created: AdminPluginView = {
      ...SIDECAR_PLUGIN,
      manifest: { ...SIDECAR_PLUGIN.manifest, id: 'custom-egress', display_name: 'Custom Egress' },
      endpoint: 'http://127.0.0.1:9202',
    };
    mockRegisterPlugin.mockResolvedValue(created);

    const { container, unmount } = mountSection({ adminWriteEnabled: true });
    await flush();

    const toggleBtn = container.querySelector(
      '[data-testid="plugins-register-toggle-btn"]',
    ) as HTMLButtonElement;
    toggleBtn.click();
    await nextTick();

    const endpointInput = container.querySelector('[data-testid="sidecar-endpoint-input"]') as HTMLInputElement;
    const secretInput = container.querySelector('[data-testid="sidecar-secret-input"]') as HTMLInputElement;
    const form = container.querySelector('[data-testid="plugins-register-form"]') as HTMLFormElement;

    // Collapsing via header toggle clears entered secret & endpoint
    endpointInput.value = 'http://127.0.0.1:9202';
    endpointInput.dispatchEvent(new Event('input'));
    secretInput.value = 'unsaved-secret';
    secretInput.dispatchEvent(new Event('input'));
    toggleBtn.click();
    await nextTick();
    expect(secretInput.value).toBe('');
    expect(endpointInput.value).toBe('');

    // Re-open and test URL validation
    toggleBtn.click();
    await nextTick();

    for (const badUrl of [
      'ftp://127.0.0.1:9202',
      'http://user:pass@127.0.0.1:9202',
      'http://127.0.0.1:9202?token=abc',
    ]) {
      endpointInput.value = badUrl;
      endpointInput.dispatchEvent(new Event('input'));
      form.dispatchEvent(new Event('submit', { cancelable: true }));
      await flush();
      expect(container.querySelector('[data-testid="sidecar-form-error"]')).not.toBeNull();
    }
    expect(mockRegisterPlugin).not.toHaveBeenCalled();

    // Valid http endpoint registers
    endpointInput.value = 'http://127.0.0.1:9202';
    endpointInput.dispatchEvent(new Event('input'));
    secretInput.value = 's3cr3t';
    secretInput.dispatchEvent(new Event('input'));
    form.dispatchEvent(new Event('submit', { cancelable: true }));
    await flush();

    expect(mockRegisterPlugin).toHaveBeenCalledWith({
      endpoint: 'http://127.0.0.1:9202',
      shared_secret: 's3cr3t',
    });
    expect(container.querySelector('[data-testid="plugin-card-custom-egress"]')).not.toBeNull();
    expect(secretInput.value).toBe('');

    unmount();
  });

  it('probes health, toggles enabled state, and unregisters external sidecar with inline confirmation', async () => {
    const health: PluginHealthView = {
      status: 'healthy',
      latency_ms: 12,
      checked_at: '2026-12-17T18:00:00Z',
    };
    mockProbePluginHealth.mockResolvedValue(health);
    mockTogglePlugin.mockResolvedValue({ ...BUILTIN_PLUGIN, enabled: false });
    mockDeletePlugin.mockResolvedValue(undefined);

    const { container, unmount } = mountSection({ adminWriteEnabled: true });
    await flush();

    // Probe health
    (container.querySelector('[data-testid="plugin-probe-btn-demo-sidecar"]') as HTMLButtonElement).click();
    await flush();
    expect(mockProbePluginHealth).toHaveBeenCalledWith('demo-sidecar');
    expect(container.querySelector('[data-testid="plugin-health-demo-sidecar"]')?.textContent).toContain(
      '12ms',
    );

    // Toggle built-in plugin
    (container.querySelector('[data-testid="plugin-toggle-btn-antigravity"]') as HTMLButtonElement).click();
    await flush();
    expect(mockTogglePlugin).toHaveBeenCalledWith('antigravity', { enabled: false });
    expect(
      container.querySelector('[data-testid="plugin-toggle-btn-antigravity"]')?.getAttribute('aria-pressed'),
    ).toBe('false');

    // Inline 2-step delete for external sidecar
    (container.querySelector('[data-testid="plugin-delete-btn-demo-sidecar"]') as HTMLButtonElement).click();
    await nextTick();
    (container.querySelector('[data-testid="plugin-confirm-delete-btn-demo-sidecar"]') as HTMLButtonElement).click();
    await flush();
    expect(mockDeletePlugin).toHaveBeenCalledWith('demo-sidecar');
    expect(container.querySelector('[data-testid="plugin-card-demo-sidecar"]')).toBeNull();

    unmount();
  });

  it('omits all write controls and register form from DOM when adminWriteEnabled is false', async () => {
    const { container, unmount } = mountSection({ adminWriteEnabled: false });
    await flush();

    expect(container.querySelector('[data-testid="plugins-register-toggle-btn"]')).toBeNull();
    expect(container.querySelector('[data-testid="plugins-register-form"]')).toBeNull();
    expect(container.querySelector('[data-testid="plugin-probe-btn-antigravity"]')).toBeNull();
    expect(container.querySelector('[data-testid="plugin-toggle-btn-antigravity"]')).toBeNull();
    expect(container.querySelector('[data-testid="plugin-delete-btn-demo-sidecar"]')).toBeNull();

    unmount();
  });
});
