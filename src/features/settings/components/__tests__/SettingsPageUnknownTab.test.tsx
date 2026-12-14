// A Settings tab id this build does not know (retired since, or written by a
// newer build before a rollback) indexed the tab table to undefined and React
// threw rendering it. The page must render Account instead.
import { render, screen } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';

const state = vi.hoisted(() => ({ settingsTab: 'retired-tab' }));

vi.mock('@/stores/systemStore', () => ({
  useSystemStore: (selector: (store: { settingsTab: string }) => unknown) => selector(state),
}));
vi.mock('@/features/settings/sub_account/components/AccountSettings', () => ({
  default: () => <div data-testid="account-settings-stub" />,
}));

import SettingsPage from '../SettingsPage';

describe('SettingsPage with an unknown tab id', () => {
  it('does not throw and shows Account', async () => {
    state.settingsTab = 'retired-tab';
    expect(() => render(<SettingsPage />)).not.toThrow();
    expect(await screen.findByTestId('account-settings-stub')).toBeTruthy();
  });

  it('does not treat an Object.prototype key as a tab', async () => {
    state.settingsTab = 'constructor';
    expect(() => render(<SettingsPage />)).not.toThrow();
    expect(await screen.findByTestId('account-settings-stub')).toBeTruthy();
  });
});
