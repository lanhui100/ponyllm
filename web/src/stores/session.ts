import { defineStore } from 'pinia';
import { ref } from 'vue';

export interface SessionUser {
  id: string;
  username: string;
  name: string;
  role: 'admin' | 'user' | string;
  enabled: boolean;
}

export const useSessionStore = defineStore('session', () => {
  const user = ref<SessionUser | null>(null);
  const role = ref<string>('');
  const token = ref<string>('');
  const sid = ref<string>('');
  const adminWriteEnabled = ref<boolean>(true);
  const restored = ref<boolean>(false);

  function hasSession(): boolean {
    return Boolean(user.value || token.value || sid.value);
  }

  function applySession(data: { user?: SessionUser | null; token?: string; sid?: string; role?: string }) {
    if (data.user) {
      user.value = data.user;
      role.value = data.user.role || data.role || 'user';
    } else if (data.role) {
      role.value = data.role;
    }
    if (data.token !== undefined) token.value = data.token;
    if (data.sid !== undefined) sid.value = data.sid;
    restored.value = true;
  }

  async function restoreUserSession(): Promise<boolean> {
    if (typeof fetch === 'undefined') return false;
    try {
      const res = await fetch('/api/user/me', { credentials: 'include' });
      if (res.ok) {
        const data = await res.json();
        if (data?.user) {
          applySession({ user: data.user, sid: data.sid || 'demo-session' });
          return true;
        }
      }
      const sessRes = await fetch('/api/admin/session', { credentials: 'include' });
      if (sessRes.ok) {
        const s = await sessRes.json();
        if (s?.authenticated) {
          applySession({
            user: s.user || { id: 'admin-1', username: 'admin', name: 'Gateway Admin', role: 'admin', enabled: true },
            sid: s.sid || 'demo-session',
            role: s.role || 'admin',
          });
          return true;
        }
      }
    } catch {
      // network offline or test environment
    }
    restored.value = true;
    return false;
  }

  async function login(username: string, password: string): Promise<{ ok: boolean; error?: string }> {
    try {
      const res = await fetch('/api/user/login', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        credentials: 'include',
        body: JSON.stringify({ username, password }),
      });
      const data = await res.json();
      if (!res.ok) {
        return { ok: false, error: data?.error?.message || '用户名或密码错误' };
      }
      applySession({
        user: data.user,
        token: data.access_token || '',
        sid: data.sid || 'demo-session',
      });
      return { ok: true };
    } catch {
      return { ok: false, error: '无法连接至网关服务' };
    }
  }

  function logout() {
    user.value = null;
    role.value = '';
    token.value = '';
    sid.value = '';
    if (typeof fetch !== 'undefined') {
      void fetch('/api/user/logout', { method: 'POST', credentials: 'include' }).catch(() => {});
    }
  }

  return {
    user,
    role,
    token,
    sid,
    adminWriteEnabled,
    restored,
    hasSession,
    applySession,
    restoreUserSession,
    login,
    logout,
  };
});
