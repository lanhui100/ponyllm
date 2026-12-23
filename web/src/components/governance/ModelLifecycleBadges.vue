<script setup lang="ts">
import type { ModelView, ModelLivenessView } from '../../types/admin';
import UiBadge from '../ui/UiBadge.vue';
import UiTooltip from '../ui/UiTooltip.vue';
import {
  livenessTooltip,
  modelExpiryLabel,
  modelExpiryTooltip,
} from './modelLifecycleHelpers';

defineProps<{
  model: ModelView;
  liveness: ModelLivenessView | null;
}>();
</script>

<template>
  <UiTooltip
    v-if="liveness && liveness.status !== 'unknown'"
    :content="livenessTooltip(liveness)"
  >
    <UiBadge
      v-if="liveness.status === 'inactive'"
      variant="destructive"
      dot
      data-testid="model-row-liveness-inactive"
    >
      失活
    </UiBadge>
    <UiBadge
      v-else-if="liveness.status === 'degraded'"
      variant="warning"
      dot
      data-testid="model-row-liveness-degraded"
    >
      降级
    </UiBadge>
    <UiBadge
      v-else-if="liveness.status === 'healthy'"
      variant="success"
      dot
      data-testid="model-row-liveness-healthy"
    >
      健康
    </UiBadge>
  </UiTooltip>

  <UiTooltip
    v-if="modelExpiryLabel(model)"
    :content="modelExpiryTooltip(model)"
  >
    <UiBadge
      :variant="modelExpiryLabel(model)!.variant"
      :data-testid="modelExpiryLabel(model)!.testid"
    >
      {{ modelExpiryLabel(model)!.text }}
    </UiBadge>
  </UiTooltip>
</template>
