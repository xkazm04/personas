import { act, renderHook } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { useTriggerDetail } from '../useTriggerDetail';

const { fetchActivity, toastCatch, copy } = vi.hoisted(() => ({
  fetchActivity: vi.fn(),
  toastCatch: vi.fn(() => vi.fn()),
  copy: vi.fn(),
}));

vi.mock('../useTriggerOperations', () => ({
  useTriggerOperations: () => ({ fetchActivity }),
}));
vi.mock('@/lib/silentCatch', () => ({ toastCatch }));
vi.mock('@/i18n/useTranslation', async () => {
  const { default: t } = await import('@/i18n/locales/en.json');
  return { useTranslation: () => ({ t, tx: (s: string, v: Record<string, unknown> = {}) => s.replace(/\{(\w+)\}/g, (_m, k: string) => String(v[k])) }) };
});
vi.mock('@/hooks/utility/interaction/useCopyToClipboard', () => ({
  useCopyToClipboard: () => ({ copied: false, copy }),
}));

describe('useTriggerDetail sample curl', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  const copySample = (): string => {
    const { result } = renderHook(() => useTriggerDetail('trigger-1', 'persona-1'));
    const stopPropagation = vi.fn();
    act(() => { result.current.copyCurlCommand({ stopPropagation } as unknown as React.MouseEvent); });
    expect(stopPropagation).toHaveBeenCalled();
    expect(copy).toHaveBeenCalledTimes(1);
    return copy.mock.calls[0]![0] as string;
  };

  it('copies a command signed from a SECRET shell variable, which the receiver requires', () => {
    const cmd = copySample();
    expect(cmd).toContain('/webhook/trigger-1');
    expect(cmd).toContain('-hmac "$SECRET"');
    expect(cmd).toContain('x-hub-signature-256: sha256=$SIG');
  });

  it('carries a placeholder, never a real secret, and is otherwise the creation-time script', async () => {
    const { buildSignedCurlSample, WEBHOOK_SECRET_PLACEHOLDER } = await import(
      '@/features/triggers/sub_triggers/webhookCurlSample'
    );
    const { getWebhookUrl } = await import('@/lib/utils/platform/triggerConstants');
    const cmd = copySample();
    expect(cmd).toContain(`SECRET='${WEBHOOK_SECRET_PLACEHOLDER}'`);
    // Same builder as the creation sheet: swapping the placeholder for a real
    // secret yields exactly the creation-time script plus the one hint line.
    const creation = buildSignedCurlSample(getWebhookUrl('trigger-1'), 'deadbeef');
    const withoutHint = cmd.split('\n').filter((l) => !l.startsWith('#')).join('\n');
    expect(withoutHint.replace(WEBHOOK_SECRET_PLACEHOLDER, 'deadbeef')).toBe(creation);
  });
});

describe('useTriggerDetail activity', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it('shows the error state when activity returns a failed result, then recovers on retry', async () => {
    fetchActivity.mockResolvedValueOnce({ ok: false, error: 'read failed' });
    fetchActivity.mockResolvedValueOnce({ ok: true, data: [] });
    const { result } = renderHook(() => useTriggerDetail('trigger-1', 'persona-1'));

    await act(async () => { await result.current.toggleActivityLog(); });
    expect(result.current.activityError).toBe(true);
    expect(result.current.activityLoading).toBe(false);

    await act(async () => { await result.current.retryActivityLog(); });
    expect(result.current.activityError).toBe(false);
    expect(fetchActivity).toHaveBeenCalledTimes(2);
  });
});
