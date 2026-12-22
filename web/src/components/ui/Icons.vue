<script setup lang="ts">
import { computed } from 'vue';

const props = withDefaults(
  defineProps<{
    name:
      | 'plus'
      | 'edit'
      | 'trash'
      | 'zap'
      | 'refresh'
      | 'chevron-down'
      | 'chevron-right'
      | 'chevron-left'
      | 'copy'
      | 'check'
      | 'info'
      | 'lock'
      | 'brain'
      | 'sparkles'
      | 'server'
      | 'key'
      | 'activity'
      | 'cross'
      | 'warning'
      | 'file-text'
      | 'image'
      | 'video'
      | 'mic'
      | 'external'
      | 'arrow-down-left'
      | 'arrow-up-right'
      | 'database'
      | 'repeat'
      | 'download'
      | 'layers'
      | 'cpu'
      | 'globe'
    | 'sun'
    | 'moon'
    | 'sliders';
    size?: number | string;
    class?: any;
  }>(),
  {
    size: 16,
    class: '',
  }
);

const pxSize = computed(() => (typeof props.size === 'number' ? `${props.size}px` : props.size));
</script>

<template>
  <svg
    xmlns="http://www.w3.org/2000/svg"
    :width="pxSize"
    :height="pxSize"
    viewBox="0 0 24 24"
    fill="none"
    stroke="currentColor"
    stroke-width="1.7"
    stroke-linecap="round"
    stroke-linejoin="round"
    :class="['inline-block align-middle shrink-0', props.class]"
  >
    <!-- plus -->
    <path v-if="name === 'plus'" d="M5 12h14M12 5v14" />
    <!-- edit -->
    <g v-else-if="name === 'edit'">
      <path d="M12 20h9" />
      <path d="M16.376 3.622a1 1 0 0 1 3.002 3.002L7.368 18.635a2 2 0 0 1-.855.506l-2.872.838a.5.5 0 0 1-.62-.62l.838-2.872a2 2 0 0 1 .506-.854z" />
    </g>
    <!-- trash (sleek Lucide trash-2) -->
    <g v-else-if="name === 'trash'">
      <path d="M3 6h18" />
      <path d="M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6" />
      <path d="M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2" />
      <line x1="10" x2="10" y1="11" y2="17" />
      <line x1="14" x2="14" y1="11" y2="17" />
    </g>
    <!-- zap -->
    <path
      v-else-if="name === 'zap'"
      d="M4 14a1 1 0 0 1-.78-1.63l9.9-10.2a.5.5 0 0 1 .86.46l-1.92 6.02A1 1 0 0 0 13 10h7a1 1 0 0 1 .78 1.63l-9.9 10.2a.5.5 0 0 1-.86-.46l1.92-6.02A1 1 0 0 0 11 14z"
    />
    <!-- refresh (clean rotate-cw) -->
    <g v-else-if="name === 'refresh'">
      <path d="M21 12a9 9 0 1 1-9-9c2.52 0 4.93 1 6.74 2.74L21 8" />
      <path d="M21 3v5h-5" />
    </g>
    <!-- chevron-down -->
    <path v-else-if="name === 'chevron-down'" d="m6 9 6 6 6-6" />
    <!-- chevron-right -->
    <path v-else-if="name === 'chevron-right'" d="m9 18 6-6-6-6" />
    <!-- chevron-left -->
    <path v-else-if="name === 'chevron-left'" d="m15 18-6-6 6-6" />
    <!-- copy -->
    <g v-else-if="name === 'copy'">
      <rect width="14" height="14" x="8" y="8" rx="2" ry="2" />
      <path d="M4 16c-1.1 0-2-.9-2-2V4c0-1.1.9-2 2-2h10c1.1 0 2 .9 2 2" />
    </g>
    <!-- check -->
    <path v-else-if="name === 'check'" d="M20 6 9 17l-5-5" />
    <!-- info -->
    <g v-else-if="name === 'info'">
      <circle cx="12" cy="12" r="9.5" />
      <path d="M12 16v-4" />
      <path d="M12 8h.01" />
    </g>
    <!-- lock -->
    <g v-else-if="name === 'lock'">
      <rect width="16" height="10" x="4" y="11" rx="2.5" />
      <path d="M8 11V7a4 4 0 0 1 8 0v4" />
    </g>
    <!-- brain (thinking) -->
    <g v-else-if="name === 'brain'">
      <path d="M12 5a3 3 0 1 0-5.997.125 4 4 0 0 0-2.526 5.77 4 4 0 0 0 .556 6.588A4 4 0 1 0 12 18Z" />
      <path d="M12 5a3 3 0 1 1 5.997.125 4 4 0 0 1 2.526 5.77 4 4 0 0 1-.556 6.588A4 4 0 1 1 12 18Z" />
      <path d="M12 5v13" />
    </g>
    <!-- sparkles (refined multi-star) -->
    <g v-else-if="name === 'sparkles'">
      <path d="M9.937 15.5A2 2 0 0 0 8.5 14.063l-6.135-1.582a.5.5 0 0 1 0-.962L8.5 9.936A2 2 0 0 0 9.937 8.5l1.582-6.135a.5.5 0 0 1 .963 0L14.063 8.5A2 2 0 0 0 15.5 9.937l6.135 1.581a.5.5 0 0 1 0 .964L15.5 14.063a2 2 0 0 0-1.437 1.437l-1.582 6.135a.5.5 0 0 1-.963 0z" />
      <path d="M20 3v4" />
      <path d="M22 5h-4" />
      <path d="M4 17v2" />
      <path d="M5 18H3" />
    </g>
    <!-- server (sleek cloud/node rack) -->
    <g v-else-if="name === 'server'">
      <rect width="18" height="7" x="3" y="3.5" rx="2" />
      <rect width="18" height="7" x="3" y="13.5" rx="2" />
      <line x1="7" x2="7.01" y1="7" y2="7" />
      <line x1="7" x2="7.01" y1="17" y2="17" />
    </g>
    <!-- key (crisp Lucide key-round, replaces broken zig-zag path) -->
    <g v-else-if="name === 'key'">
      <path d="M2.586 17.414A2 2 0 0 0 2 18.828V21a1 1 0 0 0 1 1h3a1 1 0 0 0 1-1v-1a1 1 0 0 1 1-1h1a1 1 0 0 0 1-1v-1a1 1 0 0 1 1-1h.172a2 2 0 0 0 1.414-.586l.814-.814a6.5 6.5 0 1 0-4-4z" />
      <circle cx="16.5" cy="7.5" r=".75" fill="currentColor" stroke="none" />
    </g>
    <!-- layers (for model catalog / stacked layers) -->
    <g v-else-if="name === 'layers'">
      <path d="m12.83 2.18a2 2 0 0 0-1.66 0L2.6 6.08a1 1 0 0 0 0 1.83l8.58 3.91a2 2 0 0 0 1.66 0l8.58-3.9a1 1 0 0 0 0-1.83Z" />
      <path d="m22 12.65-9.17 4.16a2 2 0 0 1-1.66 0L2 12.65" />
      <path d="m22 17.65-9.17 4.16a2 2 0 0 1-1.66 0L2 17.65" />
    </g>
    <!-- cpu (for model compute / engine) -->
    <g v-else-if="name === 'cpu'">
      <rect width="12" height="12" x="6" y="6" rx="2" />
      <rect width="4" height="4" x="10" y="10" rx="0.5" />
      <path d="M15 2v4M9 2v4M15 18v4M9 18v4M2 9h4M2 15h4M18 9h4M18 15h4" />
    </g>
    <!-- globe (for upstream provider endpoints) -->
    <g v-else-if="name === 'globe'">
      <circle cx="12" cy="12" r="9.5" />
      <path d="M12 2.5a14.5 14.5 0 0 0 0 19 14.5 14.5 0 0 0 0-19" />
      <path d="M2.5 12h19" />
    </g>
    <!-- activity -->
    <path v-else-if="name === 'activity'" d="M22 12h-4l-3 9L9 3l-3 9H2" />
    <!-- cross -->
    <path v-else-if="name === 'cross'" d="M18 6 6 18M6 6l12 12" />
    <!-- warning (triangle alert) -->
    <g v-else-if="name === 'warning'">
      <path d="m21.73 18-8-14a2 2 0 0 0-3.48 0l-8 14A2 2 0 0 0 4 21h16a2 2 0 0 0 1.73-3Z" />
      <path d="M12 9v4" />
      <path d="M12 17h.01" />
    </g>
    <!-- file-text (text modality) -->
    <g v-else-if="name === 'file-text'">
      <path d="M14.5 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7.5L14.5 2z" />
      <polyline points="14 2 14 8 20 8" />
      <line x1="16" x2="8" y1="13" y2="13" />
      <line x1="16" x2="8" y1="17" y2="17" />
      <line x1="10" x2="8" y1="9" y2="9" />
    </g>
    <!-- image (vision modality) -->
    <g v-else-if="name === 'image'">
      <rect width="18" height="18" x="3" y="3" rx="2" ry="2" />
      <circle cx="9" cy="9" r="2" />
      <path d="m21 15-3.086-3.086a2 2 0 0 0-2.828 0L6 21" />
    </g>
    <!-- video (video modality) -->
    <g v-else-if="name === 'video'">
      <path d="m22 8-6 4 6 4V8Z" />
      <rect width="14" height="12" x="2" y="6" rx="2" ry="2" />
    </g>
    <!-- mic (audio modality) -->
    <g v-else-if="name === 'mic'">
      <path d="M12 2a3 3 0 0 0-3 3v7a3 3 0 0 0 6 0V5a3 3 0 0 0-3-3Z" />
      <path d="M19 10v2a7 7 0 0 1-14 0v-2" />
      <line x1="12" x2="12" y1="19" y2="22" />
    </g>
    <!-- external -->
    <path v-else-if="name === 'external'" d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6m4-3h6v6m-11 5L21 3" />
    <!-- arrow-down-left (input/inbound) -->
    <path v-else-if="name === 'arrow-down-left'" d="M17 7 7 17M17 17H7V7" />
    <!-- arrow-up-right (output/outbound) -->
    <path v-else-if="name === 'arrow-up-right'" d="M7 17 17 7M7 7h10v10" />
    <!-- database (cache) -->
    <g v-else-if="name === 'database'">
      <ellipse cx="12" cy="5" rx="9" ry="3" />
      <path d="M3 5v14c0 1.66 4 3 9 3s9-1.34 9-3V5" />
      <path d="M3 12c0 1.66 4 3 9 3s9-1.34 9-3" />
    </g>
    <!-- repeat (calls/requests) -->
    <g v-else-if="name === 'repeat'">
      <path d="m17 2 4 4-4 4" />
      <path d="M3 11v-1a4 4 0 0 1 4-4h14" />
      <path d="m7 22-4-4 4-4" />
      <path d="M21 13v1a4 4 0 0 1-4 4H3" />
    </g>
    <!-- download -->
    <g v-else-if="name === 'download'">
      <path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4" />
      <polyline points="7 10 12 15 17 10" />
      <line x1="12" x2="12" y1="15" y2="3" />
    </g>
    <!-- sun (light theme) -->
    <g v-else-if="name === 'sun'">
      <circle cx="12" cy="12" r="4" />
      <path d="M12 2v2M12 20v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M2 12h2M20 12h2M6.34 17.66l-1.41 1.41M19.07 4.93l-1.41 1.41" />
    </g>
    <!-- moon (dark theme) -->
    <path v-else-if="name === 'moon'" d="M12 3a6 6 0 0 0 9 9 9 9 0 1 1-9-9Z" />
    <!-- sliders (routing/protocol config) -->
    <g v-else-if="name === 'sliders'">
      <line x1="21" x2="14" y1="4" y2="4" />
      <line x1="10" x2="3" y1="4" y2="4" />
      <line x1="21" x2="12" y1="12" y2="12" />
      <line x1="8" x2="3" y1="12" y2="12" />
      <line x1="21" x2="16" y1="20" y2="20" />
      <line x1="12" x2="3" y1="20" y2="20" />
      <line x1="14" x2="14" y1="2" y2="6" />
      <line x1="8" x2="8" y1="10" y2="14" />
      <line x1="16" x2="16" y1="18" y2="22" />
    </g>
  </svg>
</template>
