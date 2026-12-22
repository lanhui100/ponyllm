<script setup lang="ts">
import { computed, onBeforeUnmount, ref } from 'vue';
import Icons from '../ui/Icons.vue';
import UiBadge from '../ui/UiBadge.vue';
import UiButton from '../ui/UiButton.vue';

const SKILL_NAME = 'ponyllm-gateway-ops';
const SKILL_ZIP_PATH = '/app/skills/ponyllm-gateway-ops.zip';

const props = defineProps<{
  /** Optional explicit gateway origin override (defaults to window.location.origin). */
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
  <section class="swiss-card p-5 space-y-4" data-testid="skill-install-card">
    <div class="flex flex-wrap items-start justify-between gap-3">
      <div class="space-y-1 min-w-0">
        <div class="flex flex-wrap items-center gap-2">
          <Icons name="sparkles" size="16" class="text-teal-600" />
          <h3 class="text-base font-semibold text-slate-900">Agent 运维 Skill</h3>
          <UiBadge variant="secondary" class="font-mono text-[11px]">
            {{ SKILL_NAME }}
          </UiBadge>
        </div>
        <p class="text-[13px] text-slate-500 leading-relaxed">
          通过浏览器授权链接为 AI 助手授予最小写权限，支持管理聚合模型组（添加 / 排序 / 清理）及新增 Provider 与模型。
        </p>
      </div>

      <a
        :href="SKILL_ZIP_PATH"
        :download="`${SKILL_NAME}.zip`"
        class="inline-flex items-center justify-center gap-1.5 min-h-10 px-3.5 py-2 rounded-lg text-[13px] font-medium bg-slate-900 text-white hover:bg-slate-800 shadow-2xs transition-[color,background-color,border-color,box-shadow,transform,opacity] shrink-0"
        data-testid="skill-download-btn"
      >
        <Icons name="download" size="14" />
        <span>下载 Skill (.zip)</span>
      </a>
    </div>

    <div class="rounded-xl border border-slate-200/80 bg-slate-50/70 p-3.5 space-y-2.5">
      <div class="flex flex-wrap items-center justify-between gap-2">
        <div class="text-[12px] text-slate-600">
          <span class="font-semibold text-slate-800">快捷安装提示词</span>
          <span class="text-slate-400 mx-1.5">·</span>
          <span>发给 AI 助手即可自动下载安装并拉起授权链接</span>
        </div>

        <UiButton
          variant="outline"
          size="sm"
          class="min-w-[96px]"
          :class="copied ? 'text-emerald-700! border-emerald-200! bg-emerald-50/80!' : ''"
          data-testid="skill-copy-prompt-btn"
          @click="copyInstallPrompt"
        >
          <Icons :name="copied ? 'check' : 'copy'" size="13" />
          <span>{{ copied ? '已复制' : '复制提示词' }}</span>
        </UiButton>
      </div>

      <pre
        class="text-[12px] leading-relaxed font-mono text-slate-700 bg-white/85 border border-slate-200/70 rounded-lg p-3 overflow-x-auto whitespace-pre-wrap break-all select-all"
        data-testid="skill-install-prompt"
      >{{ installPrompt }}</pre>
    </div>
  </section>
</template>
