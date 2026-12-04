import type { KeyView, KeyTestView } from '../types/admin';

export interface CooldownSnapshot {
  recordedAtMs: number;
  initialRemainingSecs: number;
}

export interface UnifiedQuotaWindow {
  fraction: number;
  timeUntilReset?: string;
}

export interface UnifiedGeminiQuota {
  h5?: UnifiedQuotaWindow;
  weekly?: UnifiedQuotaWindow;
}

export function isLockBusyResult(testResult?: KeyTestView | null): boolean {
  if (!testResult || testResult.success !== false) return false;
  const errCode = (testResult.error_code || '').toLowerCase();
  const errMsg = (testResult.message || '').toLowerCase();
  return (
    errCode.includes('lock_busy') ||
    errMsg.includes('serialization lock') ||
    errMsg.includes('held by another replica')
  );
}

export function isProbeHardFailure(testResult?: KeyTestView | null): boolean {
  if (!testResult || testResult.success !== false) return false;
  const errCode = (testResult.error_code || '').toLowerCase();
  const errMsg = (testResult.message || '').toLowerCase();
  return (
    errCode.includes('validation') ||
    errMsg.includes('validation_required') ||
    errMsg.includes('verify your account') ||
    errCode === 'invalid_grant' ||
    errMsg.includes('invalid_grant') ||
    errMsg.includes('token has been expired') ||
    errMsg.includes('revoked') ||
    errCode.includes('policy') ||
    errMsg.includes('terms of service') ||
    errMsg.includes('suspended')
  );
}

export function judgeKeyAvailability(
  state: string,
  testResult?: KeyTestView | null
): 'available' | 'cooling' | 'unavailable' {
  if (state === 'disabled') return 'unavailable';
  if (testResult && testResult.success === false) {
    if (isLockBusyResult(testResult)) {
      return state === 'cooling_down' ? 'cooling' : 'available';
    }
    if (isProbeHardFailure(testResult)) {
      return 'unavailable';
    }
  }
  if (state === 'cooling_down') return 'cooling';
  return 'available';
}

export function extractUnifiedGeminiQuota(testResult?: KeyTestView | null): UnifiedGeminiQuota {
  if (!testResult) return {};

  if (Array.isArray(testResult.quota_groups) && testResult.quota_groups.length > 0) {
    const geminiGroup = testResult.quota_groups.find((g) =>
      g.display_name.toLowerCase().includes('gemini')
    );
    if (geminiGroup && Array.isArray(geminiGroup.buckets)) {
      let h5: UnifiedQuotaWindow | undefined;
      let weekly: UnifiedQuotaWindow | undefined;

      for (const b of geminiGroup.buckets) {
        const win = (b.window || '').toLowerCase();
        if (win === '5h') {
          if (!h5 || b.remaining_fraction < h5.fraction) {
            h5 = {
              fraction: b.remaining_fraction,
              timeUntilReset: b.time_until_reset || undefined,
            };
          }
        } else if (win === 'weekly' || win === '7d') {
          if (!weekly || b.remaining_fraction < weekly.fraction) {
            weekly = {
              fraction: b.remaining_fraction,
              timeUntilReset: b.time_until_reset || undefined,
            };
          }
        }
      }
      return { h5, weekly };
    }
  }

  if (Array.isArray(testResult.quota) && testResult.quota.length > 0) {
    let minFraction: number | null = null;
    let minReset: string | undefined;
    for (const item of testResult.quota) {
      if (!item.model_id.toLowerCase().includes('gemini')) continue;
      if (minFraction === null || item.remaining_fraction < minFraction) {
        minFraction = item.remaining_fraction;
        minReset = item.time_until_reset || undefined;
      }
    }
    if (minFraction !== null) {
      return {
        h5: {
          fraction: minFraction,
          timeUntilReset: minReset,
        },
      };
    }
  }

  return {};
}

export function recordCooldownSnapshots(
  snapshots: Map<string, CooldownSnapshot>,
  keys: KeyView[]
): void {
  const now = Date.now();
  const presentIds = new Set<string>();
  for (const k of keys) {
    presentIds.add(k.id);
    if (k.state === 'cooling_down' && typeof k.cooldown_remaining_secs === 'number') {
      snapshots.set(k.id, {
        recordedAtMs: now,
        initialRemainingSecs: k.cooldown_remaining_secs,
      });
    } else {
      snapshots.delete(k.id);
    }
  }
  for (const id of snapshots.keys()) {
    if (!presentIds.has(id)) {
      snapshots.delete(id);
    }
  }
}

export function cooldownRemainingSecsFrom(
  snapshots: Map<string, CooldownSnapshot>,
  key: KeyView,
  nowMs: number
): number | null {
  if (key.state !== 'cooling_down') return null;
  if (key.cooldown_reset_at) {
    const resetMs = Date.parse(key.cooldown_reset_at);
    if (!Number.isNaN(resetMs)) {
      return Math.max(0, Math.floor((resetMs - nowMs) / 1000));
    }
  }
  const snap = snapshots.get(key.id);
  if (snap) {
    const elapsedSecs = Math.floor((nowMs - snap.recordedAtMs) / 1000);
    return Math.max(0, snap.initialRemainingSecs - Math.max(0, elapsedSecs));
  }
  if (typeof key.cooldown_remaining_secs === 'number') {
    return Math.max(0, key.cooldown_remaining_secs);
  }
  return null;
}

export function formatCooldownDuration(secs: number | null): string {
  if (secs === null || secs <= 0) return '';
  const days = Math.floor(secs / 86400);
  const hours = Math.floor((secs % 86400) / 3600);
  const mins = Math.floor((secs % 3600) / 60);
  const remSecs = Math.floor(secs % 60);

  if (days > 0) {
    return hours > 0 ? `${days}天${hours}小时` : `${days}天`;
  }
  if (hours > 0) {
    return mins > 0 ? `${hours}小时${mins}分` : `${hours}小时`;
  }
  if (mins > 0) {
    return remSecs > 0 ? `${mins}分${remSecs}秒` : `${mins}分`;
  }
  return `${remSecs}秒`;
}
