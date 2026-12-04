import express from 'express';
import type { Request, Response } from 'express';
import cookieParser from 'cookie-parser';
import crypto from 'node:crypto';
import { createRequire } from 'node:module';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { existsSync } from 'node:fs';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const WEB_ROOT = path.resolve(__dirname, 'web');
const WEB_DIST = path.join(WEB_ROOT, 'dist');
const PORT = 3000;
const HOST = '0.0.0.0';
const STARTED_AT_MS = Date.now();

// ---------------------------------------------------------------------------
// In-memory gateway state (deterministic seed data matching OpenAPI schemas)
// ---------------------------------------------------------------------------

interface ProviderRecord {
  name: string;
  base_url: string;
  default_model: string;
  default_protocol: string;
  strategy: string;
  billing_mode: string;
  input_price: number;
  cached_price: number;
  output_price: number;
  egress_strategy: string;
  egress_pool: string[];
  ttfb_timeout_secs: number;
}

interface ModelRecord {
  provider: string;
  name: string;
  display_name: string;
  tier: string;
  context_window: string;
  protocol: string;
  priority: number;
  input_price: number | null;
  cached_price: number | null;
  output_price: number | null;
  thinking_default: string;
  thinking_max: string;
  fallbacks: string[];
}

interface KeyRecord {
  id: string;
  provider: string;
  masked_key: string;
  priority: number;
  weight: number;
  state: 'active' | 'cooling_down' | 'disabled';
  cooldown_remaining_secs?: number | null;
  cooldown_reason?: string | null;
  disabled_reason?: string | null;
  error_message?: string | null;
  usage?: Record<string, unknown> | null;
}

interface GatewayTokenRecord {
  id: string;
  name: string;
  prefix: string;
  scope: string;
  models: string[];
  created_at: string;
  last_used_at: string | null;
  revoked: boolean;
  requests_used: number;
  tokens_used: number;
}

interface UserRecord {
  id: string;
  username: string;
  name: string;
  role: 'admin' | 'user';
  enabled: boolean;
  token_count: number;
  daily_token_limit: number | null;
  daily_tokens_used: number;
  total_requests: number;
  created_at: string;
}

const providers: ProviderRecord[] = [
  {
    name: 'antigravity',
    base_url: 'https://cloudcode-pa.googleapis.com/v1internal',
    default_model: 'gemini-3.0-pro-high',
    default_protocol: 'antigravity',
    strategy: 'sticky_priority',
    billing_mode: 'quota_pool',
    input_price: 0,
    cached_price: 0,
    output_price: 0,
    egress_strategy: 'round_robin',
    egress_pool: ['direct'],
    ttfb_timeout_secs: 35,
  },
  {
    name: 'deepseek',
    base_url: 'https://api.deepseek.com/v1',
    default_model: 'deepseek-chat',
    default_protocol: 'openai_chat',
    strategy: 'weighted',
    billing_mode: 'token_usage',
    input_price: 0.27,
    cached_price: 0.07,
    output_price: 1.1,
    egress_strategy: 'direct',
    egress_pool: ['direct'],
    ttfb_timeout_secs: 30,
  },
  {
    name: 'openai',
    base_url: 'https://api.openai.com/v1',
    default_model: 'gpt-4.1',
    default_protocol: 'openai_responses',
    strategy: 'priority',
    billing_mode: 'token_usage',
    input_price: 2.0,
    cached_price: 0.5,
    output_price: 8.0,
    egress_strategy: 'priority',
    egress_pool: ['direct'],
    ttfb_timeout_secs: 45,
  },
  {
    name: 'opencode-zen',
    base_url: 'https://opencode.ai/zen/v1',
    default_model: 'glm-5.3-flash-free',
    default_protocol: 'openai_chat',
    strategy: 'round_robin',
    billing_mode: 'free_tier',
    input_price: 0,
    cached_price: 0,
    output_price: 0,
    egress_strategy: 'round_robin',
    egress_pool: ['direct'],
    ttfb_timeout_secs: 25,
  },
];

const models: ModelRecord[] = [
  {
    provider: 'antigravity',
    name: 'gemini-3.0-pro-high',
    display_name: 'Gemini 3.0 Pro High',
    tier: 'flagship',
    context_window: '1M',
    protocol: 'antigravity',
    priority: 100,
    input_price: 0,
    cached_price: 0,
    output_price: 0,
    thinking_default: 'high',
    thinking_max: 'high',
    fallbacks: ['gemini-2.5-pro', 'deepseek-reasoner'],
  },
  {
    provider: 'antigravity',
    name: 'gemini-2.5-flash',
    display_name: 'Gemini 2.5 Flash',
    tier: 'fast',
    context_window: '1M',
    protocol: 'antigravity',
    priority: 90,
    input_price: 0,
    cached_price: 0,
    output_price: 0,
    thinking_default: 'medium',
    thinking_max: 'high',
    fallbacks: ['deepseek-chat'],
  },
  {
    provider: 'deepseek',
    name: 'deepseek-chat',
    display_name: 'DeepSeek V3.2 Chat',
    tier: 'balanced',
    context_window: '128k',
    protocol: 'openai_chat',
    priority: 80,
    input_price: 0.27,
    cached_price: 0.07,
    output_price: 1.1,
    thinking_default: 'off',
    thinking_max: 'high',
    fallbacks: ['glm-5.3-flash-free'],
  },
  {
    provider: 'deepseek',
    name: 'deepseek-reasoner',
    display_name: 'DeepSeek R1 Reasoner',
    tier: 'flagship',
    context_window: '128k',
    protocol: 'openai_chat',
    priority: 85,
    input_price: 0.55,
    cached_price: 0.14,
    output_price: 2.19,
    thinking_default: 'high',
    thinking_max: 'high',
    fallbacks: ['gemini-3.0-pro-high'],
  },
  {
    provider: 'openai',
    name: 'gpt-4.1',
    display_name: 'GPT-4.1',
    tier: 'flagship',
    context_window: '1M',
    protocol: 'openai_responses',
    priority: 75,
    input_price: 2.0,
    cached_price: 0.5,
    output_price: 8.0,
    thinking_default: 'off',
    thinking_max: 'medium',
    fallbacks: ['deepseek-chat'],
  },
  {
    provider: 'opencode-zen',
    name: 'glm-5.3-flash-free',
    display_name: 'GLM 5.3 Flash (Zen Free)',
    tier: 'fast',
    context_window: '128k',
    protocol: 'openai_chat',
    priority: 60,
    input_price: 0,
    cached_price: 0,
    output_price: 0,
    thinking_default: 'off',
    thinking_max: 'low',
    fallbacks: [],
  },
];

const keys: KeyRecord[] = [
  {
    id: 'ag-alpha@ponyllm.dev',
    provider: 'antigravity',
    masked_key: 'ya29.a0Af***91k',
    priority: 1,
    weight: 10,
    state: 'active',
    usage: {
      account_tier: 'pro',
      calibration_status: 'benchmarked',
      confidence: 0.96,
      estimated_capacity_5h: 1_800_000,
      estimated_tokens_remaining_5h: 1_476_000,
      estimated_capacity_weekly: 9_600_000,
      window_5h: { prompt_tokens: 260_000, completion_tokens: 64_000, cached_tokens: 182_000, total_tokens: 324_000, requests: 46 },
      window_weekly: { prompt_tokens: 2_850_000, completion_tokens: 580_000, cached_tokens: 1_940_000, total_tokens: 3_430_000, requests: 412 },
      window_monthly: { prompt_tokens: 9_400_000, completion_tokens: 1_850_000, cached_tokens: 6_320_000, total_tokens: 11_250_000, requests: 1_380 },
      completed_5h_stats: { count: 4, total_tokens: 7_200_000, avg_tokens: 1_800_000, prompt_tokens: 1_480_000, completion_tokens: 320_000, cached_tokens: 960_000, requests: 195 },
    },
  },
  {
    id: 'ag-beta@ponyllm.dev',
    provider: 'antigravity',
    masked_key: 'ya29.a0Af***34m',
    priority: 2,
    weight: 10,
    state: 'active',
    usage: {
      account_tier: 'pro',
      calibration_status: 'benchmarked',
      confidence: 0.92,
      estimated_capacity_5h: 1_650_000,
      estimated_tokens_remaining_5h: 1_020_000,
      estimated_capacity_weekly: 8_800_000,
      window_5h: { prompt_tokens: 510_000, completion_tokens: 120_000, cached_tokens: 365_000, total_tokens: 630_000, requests: 78 },
      window_weekly: { prompt_tokens: 3_200_000, completion_tokens: 710_000, cached_tokens: 2_190_000, total_tokens: 3_910_000, requests: 486 },
      window_monthly: { prompt_tokens: 10_200_000, completion_tokens: 2_010_000, cached_tokens: 6_840_000, total_tokens: 12_210_000, requests: 1_510 },
      completed_5h_stats: { count: 3, total_tokens: 4_950_000, avg_tokens: 1_650_000, prompt_tokens: 1_340_000, completion_tokens: 310_000, cached_tokens: 890_000, requests: 170 },
    },
  },
  {
    id: 'ag-gamma@ponyllm.dev',
    provider: 'antigravity',
    masked_key: 'ya29.a0Af***72p',
    priority: 3,
    weight: 10,
    state: 'active',
    usage: {
      account_tier: 'standard',
      calibration_status: 'estimated',
      confidence: 0.84,
      estimated_capacity_5h: 950_000,
      estimated_tokens_remaining_5h: 410_000,
      estimated_capacity_weekly: 4_800_000,
      window_5h: { prompt_tokens: 440_000, completion_tokens: 100_000, cached_tokens: 290_000, total_tokens: 540_000, requests: 64 },
      window_weekly: { prompt_tokens: 1_900_000, completion_tokens: 410_000, cached_tokens: 1_210_000, total_tokens: 2_310_000, requests: 294 },
      window_monthly: { prompt_tokens: 5_400_000, completion_tokens: 1_120_000, cached_tokens: 3_560_000, total_tokens: 6_520_000, requests: 820 },
    },
  },
  {
    id: 'ag-delta@ponyllm.dev',
    provider: 'antigravity',
    masked_key: 'ya29.a0Af***55x',
    priority: 4,
    weight: 10,
    state: 'cooling_down',
    cooldown_remaining_secs: 1420,
    cooldown_reason: 'quota',
    usage: {
      account_tier: 'pro',
      calibration_status: 'benchmarked',
      confidence: 0.94,
      estimated_capacity_5h: 1_720_000,
      estimated_tokens_remaining_5h: 0,
      estimated_capacity_weekly: 9_100_000,
      window_5h: { prompt_tokens: 1_410_000, completion_tokens: 310_000, cached_tokens: 940_000, total_tokens: 1_720_000, requests: 210 },
      window_weekly: { prompt_tokens: 4_800_000, completion_tokens: 980_000, cached_tokens: 3_120_000, total_tokens: 5_780_000, requests: 690 },
      window_monthly: { prompt_tokens: 11_400_000, completion_tokens: 2_260_000, cached_tokens: 7_450_000, total_tokens: 13_660_000, requests: 1_640 },
    },
  },
  {
    id: 'ag-epsilon@ponyllm.dev',
    provider: 'antigravity',
    masked_key: 'ya29.a0Af***88q',
    priority: 5,
    weight: 10,
    state: 'active',
    usage: {
      account_tier: 'pro',
      calibration_status: 'benchmarked',
      confidence: 0.95,
      estimated_capacity_5h: 1_900_000,
      estimated_tokens_remaining_5h: 1_710_000,
      estimated_capacity_weekly: 10_200_000,
      window_5h: { prompt_tokens: 155_000, completion_tokens: 35_000, cached_tokens: 112_000, total_tokens: 190_000, requests: 24 },
      window_weekly: { prompt_tokens: 2_100_000, completion_tokens: 450_000, cached_tokens: 1_450_000, total_tokens: 2_550_000, requests: 315 },
      window_monthly: { prompt_tokens: 7_800_000, completion_tokens: 1_560_000, cached_tokens: 5_100_000, total_tokens: 9_360_000, requests: 1_120 },
    },
  },
  {
    id: 'ds-primary-01',
    provider: 'deepseek',
    masked_key: 'sk-ds***8a2f',
    priority: 1,
    weight: 20,
    state: 'active',
  },
  {
    id: 'ds-backup-02',
    provider: 'deepseek',
    masked_key: 'sk-ds***4c91',
    priority: 2,
    weight: 10,
    state: 'active',
  },
  {
    id: 'oai-prod-01',
    provider: 'openai',
    masked_key: 'sk-proj-***92d1',
    priority: 1,
    weight: 10,
    state: 'active',
  },
  {
    id: 'zen-pool-01',
    provider: 'opencode-zen',
    masked_key: 'zen-free-***01',
    priority: 1,
    weight: 10,
    state: 'active',
  },
];

const keyQuotaResults: Record<string, Record<string, unknown>> = {
  'ag-alpha@ponyllm.dev': {
    success: true,
    latency_ms: 184,
    message: 'quota probe ok',
    quota_groups: [
      {
        display_name: 'Gemini 2.5/3.0',
        buckets: [
          { bucket_id: 'gemini-5h', window: '5h', remaining_fraction: 0.82, time_until_reset: '3小时18分后重置' },
          { bucket_id: 'gemini-weekly', window: 'weekly', remaining_fraction: 0.74, time_until_reset: '4天后重置' },
        ],
      },
    ],
  },
  'ag-beta@ponyllm.dev': {
    success: true,
    latency_ms: 215,
    message: 'quota probe ok',
    quota_groups: [
      {
        display_name: 'Gemini 2.5/3.0',
        buckets: [
          { bucket_id: 'gemini-5h', window: '5h', remaining_fraction: 0.62, time_until_reset: '2小时40分后重置' },
          { bucket_id: 'gemini-weekly', window: 'weekly', remaining_fraction: 0.68, time_until_reset: '4天后重置' },
        ],
      },
    ],
  },
  'ag-gamma@ponyllm.dev': {
    success: true,
    latency_ms: 248,
    message: 'quota probe ok',
    quota_groups: [
      {
        display_name: 'Gemini 2.5/3.0',
        buckets: [
          { bucket_id: 'gemini-5h', window: '5h', remaining_fraction: 0.43, time_until_reset: '1小时52分后重置' },
          { bucket_id: 'gemini-weekly', window: 'weekly', remaining_fraction: 0.55, time_until_reset: '3天后重置' },
        ],
      },
    ],
  },
  'ag-delta@ponyllm.dev': {
    success: true,
    latency_ms: 196,
    message: 'cooling down',
    quota_groups: [
      {
        display_name: 'Gemini 2.5/3.0',
        buckets: [
          { bucket_id: 'gemini-5h', window: '5h', remaining_fraction: 0.0, time_until_reset: '23分后重置' },
          { bucket_id: 'gemini-weekly', window: 'weekly', remaining_fraction: 0.41, time_until_reset: '4天后重置' },
        ],
      },
    ],
  },
  'ag-epsilon@ponyllm.dev': {
    success: true,
    latency_ms: 172,
    message: 'quota probe ok',
    quota_groups: [
      {
        display_name: 'Gemini 2.5/3.0',
        buckets: [
          { bucket_id: 'gemini-5h', window: '5h', remaining_fraction: 0.91, time_until_reset: '4小时12分后重置' },
          { bucket_id: 'gemini-weekly', window: 'weekly', remaining_fraction: 0.86, time_until_reset: '5天后重置' },
        ],
      },
    ],
  },
};

const quotaBenchmark = {
  persisted_at_ms: Date.now() - 120_000,
  kind_5h: {
    observations: 28,
    avg_tokens: 1_720_000,
    prompt_tokens: 38_920_000,
    completion_tokens: 9_240_000,
    cached_tokens: 26_180_000,
    total_tokens: 48_160_000,
    requests: 5_264,
    completed_cycles: 11,
    avg_completed_tokens: 1_790_000,
    completed_prompt_tokens: 16_010_000,
    completed_completion_tokens: 3_680_000,
    completed_cached_tokens: 10_920_000,
    completed_total_tokens: 19_690_000,
    completed_requests: 2_140,
    first_observation_ms: Date.now() - 14 * 86400 * 1000,
    last_observation_ms: Date.now() - 120_000,
  },
  kind_weekly: {
    observations: 8,
    avg_tokens: 8_950_000,
    prompt_tokens: 58_400_000,
    completion_tokens: 13_200_000,
    cached_tokens: 39_600_000,
    total_tokens: 71_600_000,
    requests: 8_320,
    completed_cycles: 4,
    avg_completed_tokens: 9_120_000,
    completed_prompt_tokens: 29_600_000,
    completed_completion_tokens: 6_880_000,
    completed_cached_tokens: 20_100_000,
    completed_total_tokens: 36_480_000,
    completed_requests: 4_180,
    first_observation_ms: Date.now() - 28 * 86400 * 1000,
    last_observation_ms: Date.now() - 120_000,
  },
  kind_monthly: {
    observations: 3,
    avg_tokens: 32_400_000,
    prompt_tokens: 79_800_000,
    completion_tokens: 17_400_000,
    cached_tokens: 54_200_000,
    total_tokens: 97_200_000,
    requests: 11_460,
    completed_cycles: 2,
    avg_completed_tokens: 33_100_000,
    completed_prompt_tokens: 54_200_000,
    completed_completion_tokens: 12_000_000,
    completed_cached_tokens: 36_800_000,
    completed_total_tokens: 66_200_000,
    completed_requests: 7_680,
    first_observation_ms: Date.now() - 60 * 86400 * 1000,
    last_observation_ms: Date.now() - 120_000,
  },
};

const gatewayTokens: GatewayTokenRecord[] = [
  {
    id: 'gk-001',
    name: 'Claude Code CLI (Prod)',
    prefix: 'pllm_inf_8f2a',
    scope: 'inference',
    models: ['gemini-3.0-pro-high', 'deepseek-chat', 'deepseek-reasoner'],
    created_at: new Date(Date.now() - 12 * 86400 * 1000).toISOString(),
    last_used_at: new Date(Date.now() - 90_000).toISOString(),
    revoked: false,
    requests_used: 4_812,
    tokens_used: 18_420_000,
  },
  {
    id: 'gk-002',
    name: 'Grafana Telemetry Scraper',
    prefix: 'pllm_ro_3c91',
    scope: 'readonly',
    models: [],
    created_at: new Date(Date.now() - 25 * 86400 * 1000).toISOString(),
    last_used_at: new Date(Date.now() - 15_000).toISOString(),
    revoked: false,
    requests_used: 19_204,
    tokens_used: 0,
  },
  {
    id: 'gk-003',
    name: 'Cursor IDE Gateway',
    prefix: 'pllm_inf_91d4',
    scope: 'inference',
    models: ['gemini-2.5-flash', 'gpt-4.1'],
    created_at: new Date(Date.now() - 5 * 86400 * 1000).toISOString(),
    last_used_at: new Date(Date.now() - 420_000).toISOString(),
    revoked: false,
    requests_used: 1_240,
    tokens_used: 4_960_000,
  },
];

const users: UserRecord[] = [
  {
    id: 'usr-admin',
    username: 'admin',
    name: 'Gateway Admin',
    role: 'admin',
    enabled: true,
    token_count: 3,
    daily_token_limit: null,
    daily_tokens_used: 4_280_000,
    total_requests: 12_450,
    created_at: new Date(Date.now() - 60 * 86400 * 1000).toISOString(),
  },
  {
    id: 'usr-dev1',
    username: 'chen.wei',
    name: 'Chen Wei (Backend)',
    role: 'user',
    enabled: true,
    token_count: 2,
    daily_token_limit: 5_000_000,
    daily_tokens_used: 3_150_000,
    total_requests: 6_320,
    created_at: new Date(Date.now() - 30 * 86400 * 1000).toISOString(),
  },
  {
    id: 'usr-dev2',
    username: 'lin.yue',
    name: 'Lin Yue (Agent Lab)',
    role: 'user',
    enabled: true,
    token_count: 1,
    daily_token_limit: 2_000_000,
    daily_tokens_used: 1_780_000,
    total_requests: 2_915,
    created_at: new Date(Date.now() - 14 * 86400 * 1000).toISOString(),
  },
];

const recordedFrames = [
  {
    request_id: 'req_01J9XK8M4A7P2V',
    timestamp: new Date(Date.now() - 42_000).toISOString(),
    endpoint: '/v1/messages',
    provider: 'antigravity',
    model: 'gemini-3.0-pro-high',
    key_id: 'ag-alpha@ponyllm.dev',
    status_code: 200,
    latency_ms: 2140,
    ttft_ms: 385,
    prompt_tokens: 14_820,
    completion_tokens: 612,
    cached_tokens: 11_940,
    request_snippet: JSON.stringify({
      model: 'gemini-3.0-pro-high',
      stream: true,
      messages: [
        { role: 'system', content: 'You are a senior Rust systems engineer.' },
        { role: 'user', content: 'Explain how sticky priority failover prevents thundering herd on 429 cooldowns.' },
      ],
    }),
    response_snippet: JSON.stringify({
      id: 'msg_01J9XK8M',
      role: 'assistant',
      content: [
        {
          type: 'text',
          text: '**Sticky priority failover** pins traffic to the highest-priority healthy credential to preserve upstream prompt cache locality. When a 429 occurs, only the tripped key enters bounded exponential cooldown while in-flight requests transparently fail over to the next candidate.',
        },
      ],
      usage: { input_tokens: 14_820, output_tokens: 612, cache_read_input_tokens: 11_940 },
    }),
    error: null,
    stream_flow: { ttft_ms: 385, tps: 94, prompt_tokens: 14_820, completion_tokens: 612, cached_tokens: 11_940 },
  },
  {
    request_id: 'req_01J9XK7F9C1W8Q',
    timestamp: new Date(Date.now() - 165_000).toISOString(),
    endpoint: '/v1/chat/completions',
    provider: 'deepseek',
    model: 'deepseek-chat',
    key_id: 'ds-primary-01',
    status_code: 200,
    latency_ms: 1490,
    ttft_ms: 310,
    prompt_tokens: 8_400,
    completion_tokens: 420,
    cached_tokens: 6_120,
    request_snippet: JSON.stringify({
      model: 'deepseek-chat',
      messages: [{ role: 'user', content: 'Summarize the OpenAPI contract diff for `/api/admin/quota/benchmark`.' }],
    }),
    response_snippet: JSON.stringify({
      choices: [
        {
          message: {
            role: 'assistant',
            content: 'The `/api/admin/quota/benchmark` endpoint exposes persisted cross-account `kind_5h`, `kind_weekly`, and `kind_monthly` cycle averages so dashboard capacity baselines survive pod restarts.',
          },
        },
      ],
      usage: { prompt_tokens: 8_400, completion_tokens: 420, prompt_cache_hit_tokens: 6_120 },
    }),
    error: null,
    stream_flow: { ttft_ms: 310, tps: 78, prompt_tokens: 8_400, completion_tokens: 420, cached_tokens: 6_120 },
  },
  {
    request_id: 'req_01J9XK5B2E9N4Z',
    timestamp: new Date(Date.now() - 340_000).toISOString(),
    endpoint: '/v1/responses',
    provider: 'openai',
    model: 'gpt-4.1',
    key_id: 'oai-prod-01',
    status_code: 200,
    latency_ms: 1820,
    ttft_ms: 460,
    prompt_tokens: 5_210,
    completion_tokens: 345,
    cached_tokens: 3_580,
    request_snippet: JSON.stringify({
      model: 'gpt-4.1',
      messages: [{ role: 'user', content: 'Generate a SQL migration check for PostgreSQL advisory lock timeouts.' }],
    }),
    response_snippet: JSON.stringify({
      output_text: 'Use `SET LOCAL lock_timeout = \'2s\';` before `SELECT pg_try_advisory_lock(key)` so replicas never block request threads during failover.',
      usage: { input_tokens: 5_210, output_tokens: 345, cached_tokens: 3_580 },
    }),
    error: null,
    stream_flow: { ttft_ms: 460, tps: 86, prompt_tokens: 5_210, completion_tokens: 345, cached_tokens: 3_580 },
  },
  {
    request_id: 'req_01J9XK1R8T6M3K',
    timestamp: new Date(Date.now() - 620_000).toISOString(),
    endpoint: '/v1/chat/completions',
    provider: 'antigravity',
    model: 'gemini-2.5-flash',
    key_id: 'ag-delta@ponyllm.dev',
    status_code: 429,
    latency_ms: 245,
    ttft_ms: null,
    prompt_tokens: 4_120,
    completion_tokens: 0,
    cached_tokens: 0,
    request_snippet: JSON.stringify({
      model: 'gemini-2.5-flash',
      messages: [{ role: 'user', content: 'Run batch classification on 120 support tickets.' }],
    }),
    response_snippet: null,
    error: 'upstream returned 429 RESOURCE_EXHAUSTED: 5h rolling quota window reached; key ag-delta@ponyllm.dev placed in cooldown (reset in 24m) and request transparently retried on ag-epsilon@ponyllm.dev.',
    stream_flow: null,
  },
  {
    request_id: 'req_01J9XJ8P4L2D7H',
    timestamp: new Date(Date.now() - 1_120_000).toISOString(),
    endpoint: '/v1/chat/completions',
    provider: 'opencode-zen',
    model: 'glm-5.3-flash-free',
    key_id: 'zen-pool-01',
    status_code: 200,
    latency_ms: 910,
    ttft_ms: 215,
    prompt_tokens: 2_380,
    completion_tokens: 290,
    cached_tokens: 1_140,
    request_snippet: JSON.stringify({
      model: 'glm-5.3-flash-free',
      messages: [{ role: 'user', content: 'Format this JSON payload into a concise markdown changelog.' }],
    }),
    response_snippet: JSON.stringify({
      choices: [
        {
          message: {
            role: 'assistant',
            content: '- **Gateway**: Added SRI hash verification to web production build.\n- **Observability**: Enabled 24-slot TTFT connectivity sampling.',
          },
        },
      ],
      usage: { prompt_tokens: 2_380, completion_tokens: 290, cached_tokens: 1_140 },
    }),
    error: null,
    stream_flow: { ttft_ms: 215, tps: 112, prompt_tokens: 2_380, completion_tokens: 290, cached_tokens: 1_140 },
  },
];

function buildTimeseries(range: string) {
  const count = range === '24h' ? 24 : range === '7d' ? 7 : range === '30d' ? 15 : 12;
  const scale = range === '24h' ? 1 : range === '7d' ? 6 : range === '30d' ? 14 : 26;
  const now = Date.now();
  const buckets = [];

  let totalReq = 0;
  let failedReq = 0;
  let promptTok = 0;
  let compTok = 0;
  let cachedTok = 0;
  let ttftSum = 0;
  let tpsSum = 0;

  for (let i = count - 1; i >= 0; i--) {
    const wave = Math.sin((i + 1) * 0.7) * 0.25 + 1;
    const reqs = Math.round(68 * scale * wave);
    const failed = Math.max(0, Math.round(reqs * (i % 7 === 0 ? 0.025 : 0.008)));
    const prompt = Math.round(reqs * 7_850);
    const cached = Math.round(prompt * (0.68 + (i % 4) * 0.04));
    const comp = Math.round(reqs * 540);
    const ttft = Math.round(335 + Math.cos(i * 0.9) * 55);
    const tps = Math.round(84 + Math.sin(i * 0.6) * 12);

    const ts =
      range === '24h'
        ? new Date(now - i * 3600 * 1000)
        : new Date(now - i * 86400 * 1000);
    const label =
      range === '24h'
        ? `${String(ts.getHours()).padStart(2, '0')}:00`
        : `${String(ts.getMonth() + 1).padStart(2, '0')}-${String(ts.getDate()).padStart(2, '0')}`;

    buckets.push({
      timestamp: ts.toISOString(),
      label,
      requests: reqs,
      failed_requests: failed,
      prompt_tokens: prompt,
      completion_tokens: comp,
      cached_tokens: cached,
      total_tokens: prompt + comp,
      avg_ttft_ms: ttft,
      avg_tps: tps,
    });

    totalReq += reqs;
    failedReq += failed;
    promptTok += prompt;
    compTok += comp;
    cachedTok += cached;
    ttftSum += ttft;
    tpsSum += tps;
  }

  return {
    range,
    total_requests: totalReq,
    failed_requests: failedReq,
    prompt_tokens: promptTok,
    completion_tokens: compTok,
    cached_tokens: cachedTok,
    total_tokens: promptTok + compTok,
    avg_ttft_ms: Math.round(ttftSum / count),
    avg_tps: Math.round(tpsSum / count),
    buckets,
  };
}

function buildConnectivity() {
  const now = Date.now();
  const makeSlots = (baseTtft: number, degradeIdx: number) =>
    Array.from({ length: 24 }, (_, idx) => {
      const ts = new Date(now - (23 - idx) * 3600 * 1000);
      const status = idx === degradeIdx ? 'degraded' : 'ok';
      return {
        timestamp: `${String(ts.getHours()).padStart(2, '0')}:00`,
        status,
        ttft_ms: status === 'degraded' ? baseTtft + 620 : baseTtft + ((idx * 37) % 120),
        success_rate: status === 'degraded' ? 0.97 : 1.0,
      };
    });

  return {
    gateway: makeSlots(320, 17),
    providers: {
      antigravity: makeSlots(360, 14),
      deepseek: makeSlots(295, -1),
      openai: makeSlots(440, 19),
      'opencode-zen': makeSlots(230, 8),
    },
  };
}

function buildMetricsSummary() {
  const providerStats = {
    antigravity: {
      provider: 'antigravity',
      total_requests: 8_420,
      successful_requests: 8_358,
      failed_requests: 62,
      prompt_tokens: 68_400_000,
      completion_tokens: 5_120_000,
      cached_tokens: 49_932_000,
      total_tokens: 73_520_000,
      avg_ttft_ms: 372,
      avg_tps: 92,
    },
    deepseek: {
      provider: 'deepseek',
      total_requests: 6_180,
      successful_requests: 6_152,
      failed_requests: 28,
      prompt_tokens: 46_200_000,
      completion_tokens: 3_840_000,
      cached_tokens: 32_802_000,
      total_tokens: 50_040_000,
      avg_ttft_ms: 308,
      avg_tps: 76,
    },
    openai: {
      provider: 'openai',
      total_requests: 2_390,
      successful_requests: 2_379,
      failed_requests: 11,
      prompt_tokens: 18_900_000,
      completion_tokens: 1_540_000,
      cached_tokens: 12_285_000,
      total_tokens: 20_440_000,
      avg_ttft_ms: 448,
      avg_tps: 84,
    },
    'opencode-zen': {
      provider: 'opencode-zen',
      total_requests: 3_110,
      successful_requests: 3_091,
      failed_requests: 19,
      prompt_tokens: 12_600_000,
      completion_tokens: 1_210_000,
      cached_tokens: 6_930_000,
      total_tokens: 13_810_000,
      avg_ttft_ms: 224,
      avg_tps: 108,
    },
  };

  const vals = Object.values(providerStats);
  return {
    total_requests: vals.reduce((s, v) => s + v.total_requests, 0),
    successful_requests: vals.reduce((s, v) => s + v.successful_requests, 0),
    failed_requests: vals.reduce((s, v) => s + v.failed_requests, 0),
    total_failover: 148,
    prompt_tokens: vals.reduce((s, v) => s + v.prompt_tokens, 0),
    completion_tokens: vals.reduce((s, v) => s + v.completion_tokens, 0),
    cached_tokens: vals.reduce((s, v) => s + v.cached_tokens, 0),
    total_tokens: vals.reduce((s, v) => s + v.total_tokens, 0),
    stream: {
      stream_count: 18_940,
      avg_ttft_ms: 342,
      avg_tps: 88,
      total_stalls: 3,
    },
    providers: providerStats,
  };
}

// Track logged-out state per cookie so logout -> connect -> login flow works cleanly
const loggedOutSessions = new Set<string>();

async function startServer() {
  const app = express();
  app.use(express.json({ limit: '2mb' }));
  app.use(cookieParser());

  // Health & Prometheus metrics
  app.get('/health', (_req: Request, res: Response) => {
    res.json({ status: 'ok', version: '0.2.50', uptime_secs: Math.floor((Date.now() - STARTED_AT_MS) / 1000) });
  });

  app.get('/metrics', (_req: Request, res: Response) => {
    const m = buildMetricsSummary();
    res.type('text/plain').send(
      [
        `ponyllm_requests_total ${m.total_requests}`,
        `ponyllm_requests_successful_total ${m.successful_requests}`,
        `ponyllm_requests_failed_total ${m.failed_requests}`,
        `ponyllm_tokens_total{type="prompt"} ${m.prompt_tokens}`,
        `ponyllm_tokens_total{type="completion"} ${m.completion_tokens}`,
        `ponyllm_tokens_total{type="cached"} ${m.cached_tokens}`,
      ].join('\n') + '\n'
    );
  });

  // User Auth & Session endpoints
  app.get('/api/user/me', (req: Request, res: Response) => {
    if (req.cookies?.ponyllm_logged_out === '1') {
      res.status(401).json({ error: { message: 'Not authenticated', code: 'unauthorized' } });
      return;
    }
    const adminUser = users[0];
    res.json({
      user: {
        id: adminUser.id,
        username: adminUser.username,
        name: adminUser.name,
        role: adminUser.role,
        enabled: adminUser.enabled,
      },
      sid: 'ponyllm-local-sid',
    });
  });

  app.post('/api/user/login', (req: Request, res: Response) => {
    const { username, password } = req.body ?? {};
    const found = users.find((u) => u.username === username && u.enabled);
    if (!found || !password || String(password).length < 4) {
      res.status(401).json({ error: { message: '用户名或密码无效（默认演示账号: admin / ponyllm-demo）', code: 'invalid_credentials' } });
      return;
    }
    res.clearCookie('ponyllm_logged_out', { path: '/' });
    res.json({
      access_token: `jwt_demo_${crypto.randomBytes(12).toString('hex')}`,
      sid: 'ponyllm-local-sid',
      user: {
        id: found.id,
        username: found.username,
        name: found.name,
        role: found.role,
        enabled: found.enabled,
      },
    });
  });

  app.post('/api/user/logout', (_req: Request, res: Response) => {
    res.cookie('ponyllm_logged_out', '1', { httpOnly: true, sameSite: 'lax', path: '/' });
    res.json({ ok: true });
  });

  app.get('/api/admin/session', (req: Request, res: Response) => {
    const loggedOut = req.cookies?.ponyllm_logged_out === '1' || loggedOutSessions.has(String(req.cookies?.ponyllm_session || ''));
    if (loggedOut) {
      res.json({ authenticated: false });
      return;
    }
    res.json({
      authenticated: true,
      role: 'admin',
      sid: 'ponyllm-local-sid',
      user: {
        id: users[0].id,
        username: users[0].username,
        name: users[0].name,
        role: users[0].role,
        enabled: users[0].enabled,
      },
    });
  });

  // Telemetry API
  app.get('/api/metrics', (_req: Request, res: Response) => {
    res.json(buildMetricsSummary());
  });

  app.get('/api/timeseries', (req: Request, res: Response) => {
    const range = String(req.query.range || '24h');
    res.json(buildTimeseries(range));
  });

  app.get('/api/connectivity', (_req: Request, res: Response) => {
    res.json(buildConnectivity());
  });

  app.get('/api/recorder', (_req: Request, res: Response) => {
    res.json(recordedFrames);
  });

  app.get('/api/recorder/:id', (req: Request, res: Response) => {
    const found = recordedFrames.find((f) => f.request_id === req.params.id);
    if (!found) {
      res.status(404).json({ error: 'frame_not_found' });
      return;
    }
    res.json(found);
  });

  // Admin Overview & Quota
  app.get('/api/admin/overview', (_req: Request, res: Response) => {
    res.json({
      version: '0.2.50',
      providers: providers.length,
      models: models.length,
      keys_total: keys.length,
      keys_active: keys.filter((k) => k.state === 'active').length,
      admin_write_enabled: true,
      uptime_secs: Math.floor((Date.now() - STARTED_AT_MS) / 1000) + 418_200,
    });
  });

  app.get('/api/admin/service/status', (_req: Request, res: Response) => {
    res.json({ status: 'running', version: '0.2.50', admin_write_enabled: true });
  });

  app.get('/api/admin/quota', (_req: Request, res: Response) => {
    res.json({ results: keyQuotaResults });
  });

  app.get('/api/admin/quota/benchmark', (_req: Request, res: Response) => {
    res.json(quotaBenchmark);
  });

  // Providers CRUD
  app.get('/api/admin/providers', (_req: Request, res: Response) => {
    res.json(
      providers.map((p) => ({
        ...p,
        models: models.filter((m) => m.provider === p.name).length,
      }))
    );
  });

  // Models CRUD & Test
  app.get('/api/admin/models', (_req: Request, res: Response) => {
    res.json(models);
  });

  app.post('/api/admin/models', (req: Request, res: Response) => {
    const body = req.body ?? {};
    const name = String(body.name || '').trim();
    const provider = String(body.provider || '').trim();
    if (!name || !provider) {
      res.status(400).json({ error: { message: 'provider 和 name 为必填字段' } });
      return;
    }
    if (models.some((m) => m.name === name && m.provider === provider)) {
      res.status(409).json({ error: { message: `模型 ${name} 已存在于 ${provider}` } });
      return;
    }
    const created: ModelRecord = {
      provider,
      name,
      display_name: String(body.display_name || name),
      tier: String(body.tier || 'balanced'),
      context_window: String(body.context_window || '128k'),
      protocol: String(body.protocol || 'openai_chat'),
      priority: Number(body.priority ?? 50),
      input_price: body.input_price ?? null,
      cached_price: body.cached_price ?? null,
      output_price: body.output_price ?? null,
      thinking_default: String(body.thinking_default || 'off'),
      thinking_max: String(body.thinking_max || 'high'),
      fallbacks: Array.isArray(body.fallbacks) ? body.fallbacks : [],
    };
    models.push(created);
    res.status(201).json(created);
  });

  app.delete('/api/admin/models/:name', (req: Request, res: Response) => {
    const idx = models.findIndex((m) => m.name === req.params.name);
    if (idx === -1) {
      res.status(404).json({ error: { message: '模型不存在' } });
      return;
    }
    models.splice(idx, 1);
    res.json({ ok: true });
  });

  app.post('/api/admin/models/:name/test', (req: Request, res: Response) => {
    const model = models.find((m) => m.name === req.params.name);
    if (!model) {
      res.status(404).json({ error: { message: '模型不存在' } });
      return;
    }
    const latency = 180 + Math.floor(Math.random() * 190);
    res.json({
      success: true,
      latency_ms: latency,
      ttft_ms: Math.round(latency * 0.62),
      provider: model.provider,
      model: model.name,
      message: 'pong (upstream verified)',
    });
  });

  // Keys CRUD & Test
  app.get('/api/admin/keys', (_req: Request, res: Response) => {
    res.json(keys);
  });

  app.post('/api/admin/keys', (req: Request, res: Response) => {
    const body = req.body ?? {};
    const id = String(body.id || '').trim();
    const provider = String(body.provider || '').trim();
    const rawKey = String(body.api_key || '').trim();
    if (!id || !provider || !rawKey) {
      res.status(400).json({ error: { message: 'provider、id 和 api_key 为必填字段' } });
      return;
    }
    if (keys.some((k) => k.id === id)) {
      res.status(409).json({ error: { message: `密钥 ${id} 已存在` } });
      return;
    }
    const masked = rawKey.length > 8 ? `${rawKey.slice(0, 5)}***${rawKey.slice(-3)}` : '***';
    const created: KeyRecord = {
      id,
      provider,
      masked_key: masked,
      priority: Number(body.priority ?? 1),
      weight: Number(body.weight ?? 10),
      state: 'active',
    };
    keys.push(created);
    res.status(201).json(created);
  });

  app.delete('/api/admin/keys/:id', (req: Request, res: Response) => {
    const idx = keys.findIndex((k) => k.id === req.params.id);
    if (idx === -1) {
      res.status(404).json({ error: { message: '密钥不存在' } });
      return;
    }
    keys.splice(idx, 1);
    res.json({ ok: true });
  });

  app.post('/api/admin/keys/:id/test', (req: Request, res: Response) => {
    const found = keys.find((k) => k.id === req.params.id);
    if (!found) {
      res.status(404).json({ error: { message: '密钥不存在' } });
      return;
    }
    const existing = keyQuotaResults[found.id];
    const latency = 140 + Math.floor(Math.random() * 130);
    const result = existing
      ? { ...existing, latency_ms: latency }
      : { success: true, latency_ms: latency, message: 'upstream auth ok' };
    keyQuotaResults[found.id] = result;
    res.json(result);
  });

  // Gateway Keys (Tokens)
  app.get('/api/admin/gateway-keys', (_req: Request, res: Response) => {
    res.json(gatewayTokens);
  });

  app.post('/api/admin/gateway-keys', (req: Request, res: Response) => {
    const body = req.body ?? {};
    const name = String(body.name || '').trim();
    if (!name) {
      res.status(400).json({ error: { message: '名称不能为空' } });
      return;
    }
    const rand = crypto.randomBytes(16).toString('hex');
    const scope = String(body.scope || 'inference');
    const prefix = `pllm_${scope.slice(0, 3)}_${rand.slice(0, 4)}`;
    const secret = `${prefix}${rand.slice(4)}`;
    const record: GatewayTokenRecord = {
      id: `gk-${Date.now().toString(36)}`,
      name,
      prefix,
      scope,
      models: Array.isArray(body.models) ? body.models : [],
      created_at: new Date().toISOString(),
      last_used_at: null,
      revoked: false,
      requests_used: 0,
      tokens_used: 0,
    };
    gatewayTokens.unshift(record);
    res.status(201).json({ ...record, secret });
  });

  app.post('/api/admin/gateway-keys/:id/revoke', (req: Request, res: Response) => {
    const found = gatewayTokens.find((t) => t.id === req.params.id);
    if (!found) {
      res.status(404).json({ error: { message: 'Token 不存在' } });
      return;
    }
    found.revoked = true;
    res.json({ ok: true });
  });

  // Users CRUD
  app.get('/api/admin/users', (_req: Request, res: Response) => {
    res.json(users);
  });

  app.post('/api/admin/users', (req: Request, res: Response) => {
    const body = req.body ?? {};
    const username = String(body.username || '').trim();
    if (!username) {
      res.status(400).json({ error: { message: '用户名不能为空' } });
      return;
    }
    if (users.some((u) => u.username === username)) {
      res.status(409).json({ error: { message: '用户名已存在' } });
      return;
    }
    const created: UserRecord = {
      id: `usr-${Date.now().toString(36)}`,
      username,
      name: String(body.name || username),
      role: body.role === 'admin' ? 'admin' : 'user',
      enabled: true,
      token_count: 0,
      daily_token_limit: body.daily_token_limit ? Number(body.daily_token_limit) : null,
      daily_tokens_used: 0,
      total_requests: 0,
      created_at: new Date().toISOString(),
    };
    users.push(created);
    res.status(201).json(created);
  });

  app.put('/api/admin/users/:id', (req: Request, res: Response) => {
    const found = users.find((u) => u.id === req.params.id);
    if (!found) {
      res.status(404).json({ error: { message: '用户不存在' } });
      return;
    }
    if (typeof req.body?.enabled === 'boolean') {
      found.enabled = req.body.enabled;
    }
    if (req.body?.daily_token_limit !== undefined) {
      found.daily_token_limit = req.body.daily_token_limit ? Number(req.body.daily_token_limit) : null;
    }
    res.json(found);
  });

  app.post('/api/admin/users/:id/reset-usage', (req: Request, res: Response) => {
    const found = users.find((u) => u.id === req.params.id);
    if (!found) {
      res.status(404).json({ error: { message: '用户不存在' } });
      return;
    }
    found.daily_tokens_used = 0;
    res.json({ ok: true });
  });

  // OpenAI-compatible models list
  app.get('/v1/models', (_req: Request, res: Response) => {
    res.json({
      object: 'list',
      data: models.map((m) => ({
        id: m.name,
        object: 'model',
        created: Math.floor(STARTED_AT_MS / 1000),
        owned_by: m.provider,
      })),
    });
  });

  // Frontend serving: Vite dev middleware in development, static dist in production
  const useStaticDist = process.env.NODE_ENV === 'production' && existsSync(path.join(WEB_DIST, 'index.html'));

  if (useStaticDist) {
    app.use(express.static(WEB_DIST));
    app.get('*', (_req: Request, res: Response) => {
      res.sendFile(path.join(WEB_DIST, 'index.html'));
    });
  } else {
    const webRequire = createRequire(path.join(WEB_ROOT, 'package.json'));
    const viteEntry = webRequire.resolve('vite');
    const { createServer: createViteServer } = await import(pathToFileURL(viteEntry).href);
    const vite = await createViteServer({
      root: WEB_ROOT,
      configFile: path.join(WEB_ROOT, 'vite.config.ts'),
      server: {
        middlewareMode: true,
        hmr: false,
        allowedHosts: true,
      },
      appType: 'spa',
    });
    app.use(vite.middlewares);
  }

  app.listen(PORT, HOST, () => {
    console.log(`PonyLLM Console & Gateway server listening on http://${HOST}:${PORT}`);
  });
}

startServer().catch((err) => {
  console.error('Failed to start PonyLLM server:', err);
  process.exit(1);
});
