#!/usr/bin/env node
/**
 * Minimal zero-dependency Node.js (>=22) reference External Sidecar Plugin for ponyllm.
 *
 * Demonstrates the v1 control-plane wire contract:
 *   GET  /v1/manifest        - Self-describing manifest with hotspot-tiered (hot/warm/cold) fields
 *   GET  /v1/health          - Health probe
 *   POST /v1/auth/resolve    - Resolve outbound auth headers (e.g. wrapping a vendor SDK)
 *   POST /v1/models          - Discover models
 *   POST /v1/quota           - Report standardized 5h/weekly quota windows
 *   POST /v1/egress/resolve  - Return a dynamic proxy route (host validates SSRF policy)
 *
 * Usage:
 *   PORT=9101 node examples/plugins/node-sidecar-example/server.mjs
 */

import crypto from 'node:crypto';
import http from 'node:http';

const PORT = Number(process.env.PORT || 9101);
const SHARED_SECRET = process.env.PONYLLM_PLUGIN_SECRET || '';
const MAX_BODY_BYTES = 256 * 1024;

const MANIFEST = {
  id: 'example-subscription-sdk',
  display_name: 'Example Subscription SDK',
  version: '0.1.0',
  api_version: '1.0',
  kind: 'external_sidecar',
  description: 'Reference external sidecar wrapping a third-party subscription & dynamic proxy SDK.',
  capabilities: ['auth', 'quota_probe', 'egress_proxy', 'model_catalog'],
  default_protocol: 'chat',
  supports_data_plane: false,
  config_fields: [
    {
      key: 'subscription_token',
      title: 'Subscription Token',
      description: 'Primary account token or OAuth refresh token',
      field_type: 'string',
      tier: 'hot',
      required: true,
      secret: true,
    },
    {
      key: 'region',
      title: 'Preferred Region',
      description: 'Routing region hint for the vendor SDK',
      field_type: 'string',
      tier: 'warm',
      required: false,
      secret: false,
      default: 'us-east',
      enum_values: ['us-east', 'eu-west', 'ap-northeast'],
    },
    {
      key: 'proxy_pool_url',
      title: 'Dynamic Proxy Gateway',
      description: 'Optional upstream forward proxy URL (validated by ponyllm SSRF guard)',
      field_type: 'string',
      tier: 'cold',
      required: false,
      secret: false,
    },
  ],
};

function secretMatches(provided, expected) {
  if (typeof provided !== 'string') return false;
  const a = Buffer.from(provided, 'utf8');
  const b = Buffer.from(expected, 'utf8');
  if (a.length !== b.length) return false;
  return crypto.timingSafeEqual(a, b);
}

function readJson(req) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    let totalBytes = 0;
    let settled = false;

    req.on('data', (chunk) => {
      if (settled) return;
      totalBytes += chunk.length;
      if (totalBytes > MAX_BODY_BYTES) {
        settled = true;
        req.destroy();
        reject(new Error('payload too large'));
        return;
      }
      chunks.push(chunk);
    });
    req.on('end', () => {
      if (settled) return;
      settled = true;
      try {
        const raw = Buffer.concat(chunks).toString('utf8');
        resolve(raw ? JSON.parse(raw) : {});
      } catch (err) {
        reject(err);
      }
    });
    req.on('error', (err) => {
      if (settled) return;
      settled = true;
      reject(err);
    });
  });
}

function sendJson(res, status, data) {
  res.writeHead(status, { 'Content-Type': 'application/json' });
  res.end(JSON.stringify(data));
}

const server = http.createServer(async (req, res) => {
  if (SHARED_SECRET && !secretMatches(req.headers['x-ponyllm-plugin-secret'], SHARED_SECRET)) {
    return sendJson(res, 401, { error: 'unauthorized' });
  }

  try {
    if (req.method === 'GET' && req.url === '/v1/manifest') {
      return sendJson(res, 200, MANIFEST);
    }
    if (req.method === 'GET' && req.url === '/v1/health') {
      return sendJson(res, 200, {
        status: 'healthy',
        checked_at: new Date().toISOString(),
      });
    }
    if (req.method === 'POST' && req.url === '/v1/auth/resolve') {
      const payload = await readJson(req);
      const token = payload.secret_material || payload.config?.subscription_token || '';
      if (!token) return sendJson(res, 400, { error: 'missing subscription token' });
      return sendJson(res, 200, {
        headers: [['Authorization', `Bearer ${token}`]],
        account_hint: payload.account_id || 'default',
      });
    }
    if (req.method === 'POST' && req.url === '/v1/models') {
      await readJson(req);
      return sendJson(res, 200, [
        { id: 'example-pro-1', display_name: 'Example Pro 1', protocol: 'chat', context_window: 128000 },
      ]);
    }
    if (req.method === 'POST' && req.url === '/v1/quota') {
      const payload = await readJson(req);
      const now = new Date();
      const resetsAt = new Date(now.getTime() + 3 * 3600 * 1000).toISOString();
      return sendJson(res, 200, {
        account_id: payload.account_id || 'default',
        eligible: true,
        probed_at: now.toISOString(),
        windows: [
          {
            window_id: '5h',
            label: '5h Rolling',
            remaining_fraction: 0.78,
            resets_at: resetsAt,
            window_duration_secs: 18000,
            exhausted: false,
            captured_at: now.toISOString(),
          },
        ],
      });
    }
    if (req.method === 'POST' && req.url === '/v1/egress/resolve') {
      const payload = await readJson(req);
      return sendJson(res, 200, {
        proxy_url: payload.config?.proxy_pool_url || null,
        extra_headers: [],
      });
    }
    return sendJson(res, 404, { error: 'not_found' });
  } catch (err) {
    return sendJson(res, 400, { error: String(err?.message || err) });
  }
});

server.listen(PORT, '127.0.0.1', () => {
  console.log(`[example-sidecar] listening on http://127.0.0.1:${PORT}`);
});
