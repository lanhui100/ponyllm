export interface WindowUsage {
  prompt_tokens: number;
  completion_tokens: number;
  cached_tokens: number;
  total_tokens: number;
  requests: number;
}

export interface CycleStats {
  count: number;
  total_tokens: number;
  avg_tokens: number;
  prompt_tokens?: number;
  completion_tokens?: number;
  cached_tokens?: number;
  requests?: number;
}

export interface KeyCapacityEstimate {
  window_5h: WindowUsage;
  window_weekly?: WindowUsage | null;
  window_monthly?: WindowUsage | null;
  completed_5h_stats?: CycleStats | null;
  completed_weekly_stats?: CycleStats | null;
  estimated_capacity_5h?: number | null;
  estimated_tokens_remaining_5h?: number | null;
  estimated_capacity_weekly?: number | null;
  account_tier?: 'pro' | 'standard' | 'free' | 'calibrating' | 'unknown' | string | null;
  calibration_status?: 'benchmarked' | 'estimated' | 'calibrating' | string | null;
  confidence?: number | null;
}

export interface KeyView {
  id: string;
  provider: string;
  masked_key: string;
  priority: number;
  weight: number;
  state: 'active' | 'cooling_down' | 'disabled' | string;
  cooldown_remaining_secs?: number | null;
  cooldown_reset_at?: string | null;
  cooldown_reason?: 'rate_limit' | 'quota' | 'server' | 'eligibility' | string | null;
  disabled_reason?: string | null;
  error_message?: string | null;
  usage?: KeyCapacityEstimate | null;
}

export interface AntigravityQuotaBucketView {
  bucket_id: string;
  window: '5h' | 'weekly' | string;
  remaining_fraction: number;
  time_until_reset?: string | null;
}

export interface AntigravityQuotaGroupView {
  display_name: string;
  buckets: AntigravityQuotaBucketView[];
}

export interface AntigravityQuotaItemView {
  model_id: string;
  remaining_fraction: number;
  time_until_reset?: string | null;
}

export interface KeyTestView {
  success: boolean;
  latency_ms: number;
  message?: string | null;
  error_code?: string | null;
  quota_groups?: AntigravityQuotaGroupView[] | null;
  quota?: AntigravityQuotaItemView[] | null;
  usage?: KeyCapacityEstimate | null;
}

export interface QuotaBenchmarkKindView {
  observations: number;
  avg_tokens: number;
  prompt_tokens: number;
  completion_tokens: number;
  cached_tokens: number;
  total_tokens: number;
  requests: number;
  completed_cycles: number;
  avg_completed_tokens: number;
  completed_prompt_tokens: number;
  completed_completion_tokens: number;
  completed_cached_tokens: number;
  completed_total_tokens: number;
  completed_requests: number;
  first_observation_ms: number;
  last_observation_ms: number;
}

export interface QuotaCycleBenchmarkView {
  persisted_at_ms: number;
  kind_5h?: QuotaBenchmarkKindView | null;
  kind_weekly?: QuotaBenchmarkKindView | null;
  kind_monthly?: QuotaBenchmarkKindView | null;
}

export interface ProviderView {
  name: string;
  base_url: string;
  default_model: string;
  default_protocol?: string | null;
  strategy: string;
  billing_mode: string;
  input_price: number;
  cached_price: number;
  output_price: number;
  models: number;
  egress_strategy: string;
  egress_pool?: string[] | null;
  ttfb_timeout_secs?: number | null;
}

export interface ModelView {
  provider: string;
  name: string;
  display_name?: string | null;
  tier: string;
  context_window: string;
  protocol?: string | null;
  priority?: number | null;
  input_price?: number | null;
  cached_price?: number | null;
  output_price?: number | null;
  thinking_default: string;
  thinking_max: string;
  fallbacks?: string[];
  proxy?: string | null;
}

export interface ModelTestView {
  success: boolean;
  latency_ms: number;
  ttft_ms?: number | null;
  provider: string;
  model: string;
  message: string;
}

export interface OverviewView {
  version: string;
  providers: number;
  models: number;
  keys_total: number;
  keys_active: number;
  admin_write_enabled: boolean;
  uptime_secs: number;
}

export interface GatewayKeyView {
  id: string;
  name: string;
  prefix: string;
  scope: 'inference' | 'readonly' | 'admin' | string;
  models?: string[];
  created_at: string;
  last_used_at?: string | null;
  revoked: boolean;
  requests_used: number;
  tokens_used: number;
}

export interface UserView {
  id: string;
  username: string;
  name: string;
  role: 'admin' | 'user' | string;
  enabled: boolean;
  token_count: number;
  daily_token_limit?: number | null;
  daily_tokens_used: number;
  total_requests: number;
  created_at: string;
}
