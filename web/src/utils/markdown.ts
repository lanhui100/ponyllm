import DOMPurify from 'dompurify';

function escapeHtml(raw: string): string {
  return raw
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#39;');
}

export function renderFastMarkdown(source: string): string {
  if (!source) return '';
  const escaped = escapeHtml(source);
  const html = escaped
    .replace(/```(\w*)\n([\s\S]*?)```/g, '<pre class="my-2 p-3 rounded-lg bg-slate-900/90 text-slate-100 font-mono text-xs overflow-x-auto"><code>$2</code></pre>')
    .replace(/`([^`]+)`/g, '<code class="px-1.5 py-0.5 rounded bg-slate-200/70 font-mono text-[12px] text-slate-900">$1</code>')
    .replace(/\*\*([^*]+)\*\*/g, '<strong class="font-semibold">$1</strong>')
    .replace(/\n/g, '<br />');

  return DOMPurify.sanitize(html);
}
