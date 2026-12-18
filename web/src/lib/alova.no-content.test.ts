// @vitest-environment happy-dom
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { createPinia, setActivePinia } from 'pinia';
import { alova } from './alova';

function mockResponse(fields: Record<string, unknown>) {
  const resp = {
    ...fields,
    clone() {
      return resp;
    },
  };
  return resp;
}

describe('alova 204 No Content & empty body handling', () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    vi.restoreAllMocks();
  });

  it('returns undefined cleanly on HTTP 204 No Content without calling response.json()', async () => {
    const jsonSpy = vi.fn();
    vi.stubGlobal(
      'fetch',
      vi.fn().mockResolvedValue(
        mockResponse({
          ok: true,
          status: 204,
          headers: new Headers(),
          json: jsonSpy,
        }),
      ),
    );

    const res = await alova.Delete<void>('/api/admin/plugins/demo').send();
    expect(res).toBeUndefined();
    expect(jsonSpy).not.toHaveBeenCalled();
  });

  it('returns undefined cleanly when content-length is 0', async () => {
    const jsonSpy = vi.fn();
    vi.stubGlobal(
      'fetch',
      vi.fn().mockResolvedValue(
        mockResponse({
          ok: true,
          status: 200,
          headers: new Headers({ 'content-length': '0' }),
          json: jsonSpy,
        }),
      ),
    );

    const res = await alova.Delete<void>('/api/admin/plugins/demo').send();
    expect(res).toBeUndefined();
    expect(jsonSpy).not.toHaveBeenCalled();
  });

  it('handles headerless mock responses safely and parses JSON body', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn().mockResolvedValue(
        mockResponse({
          ok: true,
          status: 200,
          json: async () => ({ ok: true }),
        }),
      ),
    );

    const res = await alova.Get<{ ok: boolean }>('/api/admin/plugins').send();
    expect(res).toEqual({ ok: true });
  });
});
