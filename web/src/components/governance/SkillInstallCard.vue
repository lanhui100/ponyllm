<script setup lang="ts">
import { computed, onBeforeUnmount, ref } from 'vue';
import Icons from '../ui/Icons.vue';
import UiBadge from '../ui/UiBadge.vue';
import UiButton from '../ui/UiButton.vue';

const SKILL_NAME = 'ponyllm-gateway-ops';
const SKILL_ZIP_PATH = '/app/skills/ponyllm-gateway-ops.zip';

const props = defineProps<{
  gatewayOrigin?: string;
}>();

const emit = defineEmits<{
  (e: 'notice', message: string): void;
}>();

const copied = ref(false);
let copyTimer: ReturnType<typeof setTimeout> | null = null;

const resolvedOrigin = computed(() => {
  const explicit = props.gatewayOrigin?.trim();
  if (explicit) {
    return explicit.replace(/\/+$/, '');
  }
  if (typeof window !== 'undefined' && window.location?.origin && window.location.origin !== 'null') {
    return window.location.origin.replace(/\/+$/, '');
  }
  return 'http://127.0.0.1:8080';
});

const fullDownloadUrl = computed(() => `${resolvedOrigin.value}${SKILL_ZIP_PATH}`);

const installPrompt = computed(
  () =>
    `请帮我安装并授权 ${SKILL_NAME} skill：\n` +
    `1. 下载并解压：${fullDownloadUrl.value}\n` +
    `2. 进入解压目录运行：bash install.sh\n` +
    `3. 执行授权命令并把输出的授权链接发给我确认：\n` +
    `   python3 ~/.agents/skills/${SKILL_NAME}/scripts/gateway_ops.py --gw ${resolvedOrigin.value} auth`,
);

function markCopied() {
  copied.value = true;
  emit('notice', '已复制 Skill 安装提示词');
  if (copyTimer) clearTimeout(copyTimer);
  copyTimer = setTimeout(() => {
    copied.value = false;
    copyTimer = null;
  }, 2000);
}

async function copyInstallPrompt() {
  const text = installPrompt.value;
  try {
    if (typeof navigator !== 'undefined' && navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
      markCopied();
      return;
    }
  } catch {
    // Fallback below when clipboard API is unavailable or denied.
  }

  try {
    const textarea = document.createElement('textarea');
    textarea.value = text;
    textarea.style.position = 'fixed';
    textarea.style.opacity = '0';
    document.body.appendChild(textarea);
    textarea.select();
    document.execCommand('copy');
    document.body.removeChild(textarea);
    markCopied();
  } catch {
    emit('notice', '复制失败，请手动选中上方提示词复制');
  }
}

onBeforeUnmount(() => {
  if (copyTimer) {
    clearTimeout(copyTimer);
    copyTimer = null;
  }
});
</script>

<template>
  <!-- 单层毛玻璃面板：消除三层嵌套边框 -->
  <section class="swiss-card overflow-hidden" data-testid="skill-install-card">
    <div class="px-6 py-5 flex flex-wrap items-start justify-between gap-4 border-b border-[var(--border-row)]">
      <div class="space-y-1 min-w-0">
        <div class="flex flex-wrap items-center gap-2.5">
          <Icons name="cpu" size="16" class="text-[var(--accent-primary)]" />
          <h3 class="text-[15px] font-semibold text-[var(--text-primary)] tracking-[-0.01em]">
            Agent 运维 Skill
          </h3>
          <UiBadge variant="secondary" class="font-mono text-[11px]">
            {{ SKILL_NAME }}
          </UiBadge>
        </div>
        <p class="text-xs text-[var(--text-muted)] leading-relaxed">
          通过浏览器授权链接为 AI 助手授予最小写权限，支持管理聚合模型组及新增服务商与模型。
        </p>
      </div>

      <a
        :href="SKILL_ZIP_PATH"
        :download="`${SKILL_NAME}.zip`"
        class="inline-flex items-center justify-center gap-1.5 h-8 px-3.5 rounded-lg text-xs font-medium bg-[var(--action-primary-bg)] text-[var(--action-primary-fg)] hover:opacity-90 transition-opacity shrink-0"
        data-testid="skill-download-btn"
      >
        <Icons name="download" size="13" />
        <span>下载 Skill (.zip)</span>
      </a>
    </div>

    <!-- 单层无边框凹槽提示词区 -->
    <div class="p-5">
      <div class="rounded-xl bg-[var(--surface-inset)] p-4 space-y-3">
        <div class="flex flex-wrap items-center justify-between gap-2">
          <div class="text-xs text-[var(--text-muted)]">
            <span class="font-medium text-[var(--text-primary)]">快捷安装提示词</span>
            <span class="mx-1.5 opacity-40">·</span>
            <span>发给 AI 助手即可自动下载安装并拉起授权链接</span>
          </div>

          <UiButton
            variant="ghost"
            size="sm"
            class="h-7 px-2.5 text-xs min-w-[92px]"
            :class="
              copied
                ? 'text-[var(--status-success-fg)]! bg-[var(--status-success-bg)]!'
                : 'text-[var(--text-secondary)] hover:text-[var(--text-primary)]'
            "
            data-testid="skill-copy-prompt-btn"
            @click="copyInstallPrompt"
          >
            <Icons :name="copied ? 'check' : 'copy'" size="13" />
            <span>{{ copied ? '已复制' : '复制提示词' }}</span>
          </UiButton>
        </div>

        <pre
          class="text-xs leading-relaxed font-mono text-[var(--text-body)] overflow-x-auto whitespace-pre-wrap break-all select-all m-0"
          data-testid="skill-install-prompt"
        >{{ installPrompt }}</pre>
      </div>
    </div>
  </section>
</template>
