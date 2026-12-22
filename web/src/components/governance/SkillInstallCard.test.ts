// @vitest-environment happy-dom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { createApp, defineComponent, h, nextTick } from 'vue';
import SkillInstallCard from './SkillInstallCard.vue';

function mountCard(props: { gatewayOrigin?: string } = {}, onNotice?: (msg: string) => void) {
  const container = document.createElement('div');
  document.body.appendChild(container);
  const Host = defineComponent({
    render: () =>
      h(SkillInstallCard, {
        ...props,
        onNotice: onNotice ?? (() => {}),
      }),
  });
  const app = createApp(Host);
  app.mount(container);
  return {
    container,
    cleanup() {
      app.unmount();
      if (container.parentNode) {
        container.parentNode.removeChild(container);
      }
    },
  };
}

describe('SkillInstallCard', () => {
  beforeEach(() => {
    vi.restoreAllMocks();
  });

  afterEach(() => {
    document.body.innerHTML = '';
  });

  it('renders one-click ZIP download link and concise install prompt bound to gateway origin', () => {
    const { container, cleanup } = mountCard({
      gatewayOrigin: 'https://tokens.ponyjob.top/',
    });

    const downloadLink = container.querySelector(
      '[data-testid="skill-download-btn"]',
    ) as HTMLAnchorElement | null;
    expect(downloadLink).not.toBeNull();
    expect(downloadLink?.getAttribute('href')).toBe('/app/skills/ponyllm-gateway-ops.zip');
    expect(downloadLink?.getAttribute('download')).toBe('ponyllm-gateway-ops.zip');

    const promptText =
      container.querySelector('[data-testid="skill-install-prompt"]')?.textContent || '';
    expect(promptText).toContain('https://tokens.ponyjob.top/app/skills/ponyllm-gateway-ops.zip');
    expect(promptText).toContain('bash install.sh');
    expect(promptText).toContain(
      'python3 ~/.agents/skills/ponyllm-gateway-ops/scripts/gateway_ops.py --gw https://tokens.ponyjob.top auth',
    );
    cleanup();
  });

  it('copies the install prompt to clipboard and emits notice', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      value: { writeText },
    });

    const notices: string[] = [];
    const { container, cleanup } = mountCard(
      { gatewayOrigin: 'https://gw.example.com' },
      (msg) => notices.push(msg),
    );

    const copyBtn = container.querySelector(
      '[data-testid="skill-copy-prompt-btn"]',
    ) as HTMLButtonElement | null;
    expect(copyBtn).not.toBeNull();
    copyBtn?.click();
    await nextTick();
    await nextTick();

    expect(writeText).toHaveBeenCalledTimes(1);
    expect(writeText.mock.calls[0][0]).toContain(
      'https://gw.example.com/app/skills/ponyllm-gateway-ops.zip',
    );
    expect(copyBtn?.textContent).toContain('已复制');
    expect(notices).toContain('已复制 Skill 安装提示词');
    cleanup();
  });
});
