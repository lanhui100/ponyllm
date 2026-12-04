import type { RecordedFrame } from '../types/telemetry';

export function scrubSecrets(input: string): string {
  if (!input) return '';
  return input
    .replace(/\b(sk-[A-Za-z0-9_-]{8,})\b/g, 'sk-***REDACTED***')
    .replace(/\b(ya29\.[A-Za-z0-9._-]{8,})\b/g, 'ya29.***REDACTED***')
    .replace(/\b(pllm_[A-Za-z0-9_-]{8,})\b/g, 'pllm_***REDACTED***')
    .replace(/(Bearer\s+)[A-Za-z0-9._-]{10,}/gi, '$1***REDACTED***');
}

export function generateCurlCommand(frame: RecordedFrame, origin: string): string {
  const baseUrl = origin || 'http://localhost:3000';
  const endpoint = frame.endpoint.startsWith('/') ? frame.endpoint : `/${frame.endpoint}`;
  const body = frame.request_snippet
    ? scrubSecrets(frame.request_snippet).replace(/'/g, "'\\''")
    : JSON.stringify({ model: frame.model || 'auto', messages: [{ role: 'user', content: 'ping' }] });

  return [
    `curl -X POST '${baseUrl}${endpoint}' \\`,
    `  -H 'Content-Type: application/json' \\`,
    `  -H 'Authorization: Bearer $PONYLLM_API_KEY' \\`,
    `  -d '${body}'`,
  ].join('\n');
}
