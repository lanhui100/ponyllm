export interface StreamFlowSummary {
  stream_count: number;
  avg_ttft_ms?: number | null;
  avg_tps?: number | null;
  total_stalls: number;
}

export interface ProviderMetrics {
  provider: string;
  total_requests?: number;
  successful_requests?: number;
  failed_requests?: number;
  prompt_tokens: number;
  completion_tokens: number;
  cached_tokens: number;
  total_tokens: number;
  avg_ttft_ms?: number | null;
  avg_tps?: number | null;
  uptime_slots?: Array<'ok' | 'degraded' | 'error' | 'empty'>;
}

export interface MetricsSummary {
  total_requests: number;
  successful_requests: number;
  failed_requests: number;
  total_failover: number;
  prompt_tokens: number;
  completion_tokens: number;
  cached_tokens: number;
  total_tokens: number;
  stream?: StreamFlowSummary;
  providers?: Record<string, ProviderMetrics>;
}

export interface TimeseriesBucket {
  timestamp: string;
  label: string;
  requests: number;
  failed_requests: number;
  prompt_tokens: number;
  completion_tokens: number;
  cached_tokens: number;
  total_tokens: number;
  avg_ttft_ms?: number | null;
  avg_tps?: number | null;
}

export interface TimeseriesHistoryResponse {
  range: '24h' | '7d' | '30d' | 'all';
  total_requests: number;
  failed_requests: number;
  prompt_tokens: number;
  completion_tokens: number;
  cached_tokens: number;
  total_tokens: number;
  avg_ttft_ms?: number | null;
  avg_tps?: number | null;
  buckets: TimeseriesBucket[];
}

export interface ConnectivitySlot {
  timestamp: string;
  status: 'ok' | 'degraded' | 'error' | 'empty';
  ttft_ms?: number | null;
  success_rate?: number;
}

export interface ConnectivityBarSeries {
  gateway: ConnectivitySlot[];
  providers: Record<string, ConnectivitySlot[]>;
}

export interface RecordedFrameStreamFlow {
  ttft_ms?: number | null;
  tps?: number | null;
  prompt_tokens?: number | null;
  completion_tokens?: number | null;
  cached_tokens?: number | null;
}

export interface RecordedFrame {
  request_id: string;
  timestamp: string;
  endpoint: string;
  provider?: string | null;
  model?: string | null;
  key_id: string;
  status_code?: number | null;
  latency_ms: number;
  ttft_ms?: number | null;
  prompt_tokens?: number | null;
  completion_tokens?: number | null;
  cached_tokens?: number | null;
  request_snippet?: string | null;
  response_snippet?: string | null;
  error?: string | null;
  stream_flow?: RecordedFrameStreamFlow | null;
}
