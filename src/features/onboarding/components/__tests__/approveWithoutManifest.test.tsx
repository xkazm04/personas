import { describe, it, expect, vi, beforeEach } from 'vitest';
import { act, render, renderHook, screen, waitFor } from '@testing-library/react';

// Bypass IPC token wait.
(globalThis as Record<string, unknown>).__IPC_TOKEN = 'test-token';

const manifestSpy = vi.fn();
const approveSpy = vi.fn();
const toastCatchSpy = vi.fn(() => vi.fn());

vi.mock('@/api/overview/reviews', () => ({
  getTrendingTemplates: () => Promise.resolve([]),
  listDesignReviews: () => Promise.resolve([]),
}));
vi.mock('@/api/system/desktop', () => ({
  discoverDesktopApps: () => Promise.resolve([]),
  getDesktopConnectorManifest: (name: string) => manifestSpy(name),
  approveDesktopCapabilities: (name: string, caps: unknown) => approveSpy(name, caps),
}));
vi.mock('@/lib/silentCatch', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/silentCatch')>()),
  toastCatch: (...args: unknown[]) => toastCatchSpy(...(args as [])),
}));

import en from '@/i18n/locales/en.json';
// `approve_no_manifest` is a new key the Director adds to en.json; until then the mock carries it.
const NO_MANIFEST = 'No connector for this app yet, so nothing was approved.';
const t = { ...en, onboarding: { ...en.onboarding, approve_no_manifest: NO_MANIFEST } };
vi.mock('@/i18n/useTranslation', () => ({
  useTranslation: () => ({ t, tx: (s: string) => s }),
}));

import { useSystemStore } from '@/stores/systemStore';
import { useOnboardingState } from '../useOnboardingState';
import { DesktopDiscoveryStep } from '../DesktopDiscoveryStep';

const APP = 'desktop_obsidian';

/**
 * Approve used to add the app to the approved set even when the manifest lookup returned
 * null and no grant was written: the row turned green and said Approved for nothing.
 */
describe('desktop app Approve with no connector manifest', () => {
  beforeEach(() => {
    manifestSpy.mockReset();
    approveSpy.mockReset();
    toastCatchSpy.mockClear();
    useSystemStore.setState({ onboardingActive: true });
  });

  it('writes nothing, is not Approved, and says why', async () => {
    manifestSpy.mockResolvedValue(null);
    const { result } = renderHook(() => useOnboardingState());
    await act(async () => {
      await result.current.handleApproveApp(APP);
    });
    expect(approveSpy).not.toHaveBeenCalled();
    expect(result.current.approvedApps.has(APP)).toBe(false);
    expect(result.current.unapprovableApps.has(APP)).toBe(true);

    render(
      <DesktopDiscoveryStep
        apps={[{ connector_name: APP, label: 'Obsidian', installed: true, running: false, version: null } as never]}
        scanState={{ phase: 'success', error: null } as never}
        approvedApps={result.current.approvedApps}
        unapprovableApps={result.current.unapprovableApps}
        approvingApp={null}
        onApprove={vi.fn()}
        onRetry={vi.fn()}
      />,
    );
    expect(screen.getByTestId(`desktop-approve-no-manifest-${APP}`).textContent).toBe(NO_MANIFEST);
    expect(screen.queryByText(en.onboarding.approved)).toBeNull();
  });

  it('manifest present and grant resolves: Approved, as before', async () => {
    manifestSpy.mockResolvedValue({ capabilities: ['read'] });
    approveSpy.mockResolvedValue(undefined);
    const { result } = renderHook(() => useOnboardingState());
    await act(async () => {
      await result.current.handleApproveApp(APP);
    });
    expect(approveSpy).toHaveBeenCalledWith(APP, ['read']);
    await waitFor(() => expect(result.current.approvedApps.has(APP)).toBe(true));
    expect(result.current.unapprovableApps.has(APP)).toBe(false);
  });

  it('grant rejects: the approve_failed toast, not Approved', async () => {
    manifestSpy.mockResolvedValue({ capabilities: ['read'] });
    approveSpy.mockRejectedValue(new Error('denied'));
    const { result } = renderHook(() => useOnboardingState());
    await act(async () => {
      await result.current.handleApproveApp(APP);
    });
    expect(result.current.approvedApps.has(APP)).toBe(false);
    expect(toastCatchSpy).toHaveBeenCalledWith(`useOnboardingState:approveApp:${APP}`, en.onboarding.approve_failed);
  });
});
