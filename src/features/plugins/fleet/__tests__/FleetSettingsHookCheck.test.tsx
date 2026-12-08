import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/react';
import type { FleetHookStatus } from '@/lib/bindings/FleetHookStatus';

/**
 * A FAILED HOOK CHECK IS NOT "LOADING".
 *
 * `fleet_check_hooks` fails on an unreadable or malformed Claude settings
 * file. The error went to `silentCatch`, `status` stayed null, and the banner's
 * only rendering of null was its loading band, so the page said "still
 * checking" forever and Refresh repeated the same silent failure.
 */

(globalThis as Record<string, unknown>).__IPC_TOKEN = 'test-token';

const checkHooks = vi.fn();
const installHooks = vi.fn();
const uninstallHooks = vi.fn();
vi.mock('@/api/fleet/fleet', () => ({
  checkHooks: () => checkHooks(),
  installHooks: () => installHooks(),
  uninstallHooks: () => uninstallHooks(),
}));

vi.mock('@/lib/silentCatch', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/silentCatch')>()),
  toastCatch: () => () => {},
  silentCatch: () => () => {},
}));

const t = new Proxy(
  {},
  {
    get: (_o, section) =>
      new Proxy({}, {
        get: (_s, key) => new Proxy({}, {
          get: (_k, leaf) => (leaf === Symbol.toPrimitive || leaf === 'toString'
            ? () => `${String(section)}.${String(key)}`
            : `${String(section)}.${String(key)}.${String(leaf)}`),
        }),
      }),
  },
);
vi.mock('@/i18n/useTranslation', () => ({
  useTranslation: () => ({ t, tx: (s: unknown) => String(s) }),
}));
vi.mock('@/i18n/DebtText', () => ({
  debtText: (k: string) => k,
  DebtText: ({ k }: { k: string }) => <>{k}</>,
}));

// Stable, as the real store action is: `refresh` depends on it, and a fresh
// function per render would re-run the mount check on every render.
const systemState = { fleetApplyHookStatus: () => {} };
vi.mock('@/stores/systemStore', () => ({
  useSystemStore: (selector: (s: typeof systemState) => unknown) => selector(systemState),
}));

// The page's other panels have their own data and tests; this one is about the banner.
vi.mock('../FleetMobilePreview', () => ({ FleetMobilePreview: () => null }));
vi.mock('../FleetPairDevice', () => ({ FleetPairDevice: () => null }));
vi.mock('../sub_settings/FleetTerminalSettings', () => ({ FleetTerminalSettings: () => null }));
vi.mock('../sub_settings/FleetAutoHibernateSettings', () => ({ FleetAutoHibernateSettings: () => null }));
vi.mock('../sub_settings/FleetStateCutoffSettings', () => ({ FleetStateCutoffSettings: () => null }));
vi.mock('../sub_settings/FleetProcessScanner', () => ({ FleetProcessScanner: () => null }));
vi.mock('../sub_settings/FleetHookEntries', () => ({ FleetHookEntries: () => null }));

const INSTALLED = { installed: true, portMatches: true, installedPort: 17321 } as unknown as FleetHookStatus;
const REASON = 'settings.json: expected value at line 3 column 1';

async function mount() {
  const { default: FleetSettingsPage } = await import('../sub_settings/FleetSettingsPage');
  return render(<FleetSettingsPage />);
}

beforeEach(() => {
  checkHooks.mockReset();
  installHooks.mockReset();
  uninstallHooks.mockReset();
});

describe('Fleet Settings hook check', () => {
  it('shows a failed-check state with the reason, not the loading state', async () => {
    checkHooks.mockRejectedValue(new Error(REASON));
    await mount();
    const band = await screen.findByTestId('fleet-hooks-banner-failed');
    expect(band).toHaveTextContent(REASON);
    expect(screen.queryByTestId('fleet-hooks-banner-loading')).not.toBeInTheDocument();
  });

  it('Refresh after a failure retries and clears the error on success', async () => {
    checkHooks.mockRejectedValueOnce(new Error(REASON)).mockResolvedValue(INSTALLED);
    await mount();
    await screen.findByTestId('fleet-hooks-banner-failed');

    fireEvent.click(screen.getByTestId('fleet-refresh-hooks'));
    await screen.findByTestId('fleet-hooks-banner-installed');
    expect(screen.queryByTestId('fleet-hooks-banner-failed')).not.toBeInTheDocument();
    expect(checkHooks).toHaveBeenCalledTimes(2);
  });

  it('keeps Install and Uninstall usable while the check is failed', async () => {
    checkHooks.mockRejectedValue(new Error(REASON));
    installHooks.mockResolvedValue(INSTALLED);
    await mount();
    await screen.findByTestId('fleet-hooks-banner-failed');

    expect(screen.getByTestId('fleet-install-hooks')).not.toBeDisabled();
    expect(screen.getByTestId('fleet-uninstall-hooks')).not.toBeDisabled();

    fireEvent.click(screen.getByTestId('fleet-install-hooks'));
    await waitFor(() => expect(screen.getByTestId('fleet-hooks-banner-installed')).toBeInTheDocument());
  });
});
