<script setup lang="ts">
/**
 * BrandLogo — PonyLLM 极简画笔笔触骏马徽标
 * 以流畅的变宽画笔笔触勾勒马首、昂扬颈线与暖陶土橙飘逸马鬃；
 * 严格遵循三色系克制原则：无渐变、无 3D、无荧光，在 24px–56px 均保持高辨识度。
 */
withDefaults(
  defineProps<{
    size?: number;
    variant?: 'squircle' | 'mark';
  }>(),
  {
    size: 28,
    variant: 'squircle',
  }
);
</script>

<template>
  <span
    v-if="variant === 'squircle'"
    class="brand-logo-squircle inline-flex items-center justify-center shrink-0 select-none"
    :style="{
      width: `${size}px`,
      height: `${size}px`,
      borderRadius: `${Math.round(size * 0.28)}px`,
    }"
    aria-hidden="true"
  >
    <svg
      :width="Math.round(size * 0.78)"
      :height="Math.round(size * 0.78)"
      viewBox="0 0 32 32"
      fill="none"
      xmlns="http://www.w3.org/2000/svg"
    >
      <!-- Swept Terracotta Brush Mane (Primary Arc + Secondary Wisp) -->
      <path
        d="M13.6 7.4C9.5 9.2 6.6 13.6 5.5 19.6C5.2 21.3 5.4 23.0 5.9 24.4C6.7 21.8 8.0 18.6 9.8 15.6C11.4 13.0 12.9 10.4 14.3 8.4C14.7 7.8 14.2 7.1 13.6 7.4Z"
        fill="var(--accent-primary, #e25822)"
      />
      <path
        d="M10.4 16.8C8.8 18.8 7.8 21.2 7.4 23.8C8.5 22.0 9.8 20.0 11.2 18.0C11.5 17.5 10.9 16.2 10.4 16.8Z"
        fill="var(--accent-primary, #e25822)"
        opacity="0.72"
      />
      <!-- Continuous Tapered Ink Brush: Neck Crest -> Ear -> Nose Bridge -> Muzzle -> Jaw -> Chest -->
      <path
        d="M10.8 26.8C9.8 21.6 10.8 15.4 14.0 10.0L15.4 4.8C15.6 4.2 16.4 4.1 16.8 4.6L19.0 7.8C21.8 9.2 24.4 11.4 26.4 14.4C27.1 15.4 26.7 16.8 25.5 17.2C24.2 17.6 22.6 17.1 21.0 16.0C20.2 15.4 19.4 15.1 18.8 15.4C17.4 17.8 17.8 21.8 20.4 26.4C20.7 27.0 20.0 27.6 19.3 27.3C16.2 25.6 14.8 21.0 15.8 16.4C16.2 14.4 17.6 13.2 19.4 13.2C20.8 13.2 22.2 14.2 23.6 15.0C24.1 15.3 24.5 15.0 24.2 14.4C22.6 12.2 20.4 10.5 17.8 9.4C17.4 9.2 17.1 8.9 16.9 8.5L16.1 7.4L15.6 9.8C15.5 10.2 15.4 10.6 15.2 10.9C12.7 15.4 12.1 21.0 12.9 26.2C13.0 27.1 11.1 27.6 10.8 26.8Z"
        fill="var(--brand-logo-ink, #ffffff)"
      />
    </svg>
  </span>

  <svg
    v-else
    :width="size"
    :height="size"
    viewBox="0 0 32 32"
    fill="none"
    xmlns="http://www.w3.org/2000/svg"
    aria-hidden="true"
  >
    <path
      d="M13.6 7.4C9.5 9.2 6.6 13.6 5.5 19.6C5.2 21.3 5.4 23.0 5.9 24.4C6.7 21.8 8.0 18.6 9.8 15.6C11.4 13.0 12.9 10.4 14.3 8.4C14.7 7.8 14.2 7.1 13.6 7.4Z"
      fill="var(--accent-primary, #e25822)"
    />
    <path
      d="M10.4 16.8C8.8 18.8 7.8 21.2 7.4 23.8C8.5 22.0 9.8 20.0 11.2 18.0C11.5 17.5 10.9 16.2 10.4 16.8Z"
      fill="var(--accent-primary, #e25822)"
      opacity="0.72"
    />
    <path
      d="M10.8 26.8C9.8 21.6 10.8 15.4 14.0 10.0L15.4 4.8C15.6 4.2 16.4 4.1 16.8 4.6L19.0 7.8C21.8 9.2 24.4 11.4 26.4 14.4C27.1 15.4 26.7 16.8 25.5 17.2C24.2 17.6 22.6 17.1 21.0 16.0C20.2 15.4 19.4 15.1 18.8 15.4C17.4 17.8 17.8 21.8 20.4 26.4C20.7 27.0 20.0 27.6 19.3 27.3C16.2 25.6 14.8 21.0 15.8 16.4C16.2 14.4 17.6 13.2 19.4 13.2C20.8 13.2 22.2 14.2 23.6 15.0C24.1 15.3 24.5 15.0 24.2 14.4C22.6 12.2 20.4 10.5 17.8 9.4C17.4 9.2 17.1 8.9 16.9 8.5L16.1 7.4L15.6 9.8C15.5 10.2 15.4 10.6 15.2 10.9C12.7 15.4 12.1 21.0 12.9 26.2C13.0 27.1 11.1 27.6 10.8 26.8Z"
      fill="var(--text-primary, #18181b)"
    />
  </svg>
</template>

<style scoped>
.brand-logo-squircle {
  --brand-logo-bg: #18181b;
  --brand-logo-ink: #ffffff;
  background: var(--brand-logo-bg);
  box-shadow:
    inset 0 1px 0 rgba(255, 255, 255, 0.16),
    0 2px 6px rgba(24, 24, 27, 0.14);
}

:global(.dark) .brand-logo-squircle,
:global([data-theme="dark"]) .brand-logo-squircle {
  --brand-logo-bg: #232328;
  --brand-logo-ink: #f4f4f5;
  border: 1px solid rgba(255, 255, 255, 0.12);
  box-shadow:
    inset 0 1px 0 rgba(255, 255, 255, 0.12),
    0 2px 8px rgba(0, 0, 0, 0.45);
}
</style>
