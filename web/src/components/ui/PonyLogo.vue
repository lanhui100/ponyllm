<script setup lang="ts">
withDefaults(
  defineProps<{
    size?: number;
  }>(),
  {
    size: 32,
  }
);
</script>

<template>
  <svg
    :width="size"
    :height="size"
    viewBox="0 0 32 32"
    fill="none"
    xmlns="http://www.w3.org/2000/svg"
    aria-hidden="true"
    class="shrink-0"
  >
    <rect width="32" height="32" rx="7" fill="#0F172A" />
    <path
      d="M9 7C9 6.44772 9.44772 6 10 6H13C13.5523 6 14 6.44772 14 7V25C14 25.5523 13.5523 26 13 26H10C9.44772 26 9 25.5523 9 25V7Z"
      fill="#F97316"
    />
    <path
      d="M14 6H19C24 6 26.5 9 26.5 13C26.5 16.5 24 19 20 19.5L24.5 25C24.8 25.5 24.3 26 23.7 26H20C19.5 26 19 25.7 18.7 25.2L15 20H14V6Z"
      fill="#F97316"
    />
    <circle cx="18.5" cy="12.5" r="1.5" fill="#FFFFFF" />
    <path d="M18 3.5C18 3.5 20 4.5 19.5 6H16.5L18 3.5Z" fill="#FB923C" />
  </svg>
</template>
