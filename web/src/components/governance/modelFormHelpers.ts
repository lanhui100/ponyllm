export interface EditablePricingPeriod {
  name?: string;
  start_time: string;
  end_time: string;
  input_price: string;
  cached_price: string;
  output_price: string;
  include_weekends: boolean;
}

/** 短窗频率限额编辑态：数值字段以字符串承载，空串 = 未配置。 */
export interface EditableRateLimits {
  rpm: string;
  tpm: string;
  window_secs: string;
  concurrency: string;
  count_cached: boolean;
}

export function emptyRateLimits(): EditableRateLimits {
  // count_cached 默认 true，与后端 RateLimits 默认口径一致（后端 None 视为按上游全计）。
  return { rpm: '', tpm: '', window_secs: '', concurrency: '', count_cached: true };
}

export function parseOptionalNumber(raw: string): number | undefined {
  const t = raw.trim();
  if (!t) return undefined;
  const v = Number(t);
  return Number.isFinite(v) ? v : NaN;
}

/** 频率限额数值字段：非空时必须是 >= 1 的整数，返回 undefined 表示未配置。 */
export function parsePositiveInt(raw: string): number | undefined {
  const t = raw.trim();
  if (!t) return undefined;
  const v = Number(t);
  if (!Number.isInteger(v) || v < 1) return NaN;
  return v;
}

/** 将编辑态频率限额收敛为提交 payload：空数值字段全部剔除；
    全部未配置时返回 undefined（不覆盖 provider 级默认/既有值）。 */
export function buildRateLimitsPayload(
  rateLimits: EditableRateLimits,
): { rpm?: number; tpm?: number; window_secs?: number; concurrency?: number; count_cached?: boolean } | undefined {
  const rpm = parsePositiveInt(rateLimits.rpm);
  const tpm = parsePositiveInt(rateLimits.tpm);
  const windowSecs = parsePositiveInt(rateLimits.window_secs);
  const concurrency = parsePositiveInt(rateLimits.concurrency);
  if (
    (rpm !== undefined && !Number.isFinite(rpm)) ||
    (tpm !== undefined && !Number.isFinite(tpm)) ||
    (windowSecs !== undefined && !Number.isFinite(windowSecs)) ||
    (concurrency !== undefined && !Number.isFinite(concurrency))
  ) {
    return undefined; // 标记非法，由调用方报错
  }
  const limits: { rpm?: number; tpm?: number; window_secs?: number; concurrency?: number; count_cached?: boolean } = {};
  if (rpm !== undefined) limits.rpm = rpm;
  if (tpm !== undefined) limits.tpm = tpm;
  if (windowSecs !== undefined) limits.window_secs = windowSecs;
  if (concurrency !== undefined) limits.concurrency = concurrency;
  // count_cached 显式下发（true/false 均可表达），与后端默认 true 对齐；
  // 仅当没有任何数值字段时视为未配置（undefined → 缺省不改动）。
  if (Object.keys(limits).length > 0 || rateLimits.count_cached !== true) {
    limits.count_cached = rateLimits.count_cached;
  }
  if (Object.keys(limits).length === 0) return undefined;
  return limits;
}
