/**
 * ByomApiKeyManager - the Qwen Cloud key row (keyring-backed).
 *
 * The load-bearing case: a refused keyring write must be visible on the row.
 * Before, the failure was only logged, so the editor stayed open with no
 * signal and nothing distinguished "refused" from "still saving".
 */
import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor, within } from '@testing-library/react';

(globalThis as Record<string, unknown>).__IPC_TOKEN = 'test-token';

const qwen = vi.hoisted(() => ({
  getQwenStatus: vi.fn(),
  setQwenCredentials: vi.fn(),
  clearQwenCredentials: vi.fn(),
}));

vi.mock('@/api/system/qwen', () => qwen);
const providerKeys = vi.hoisted(() => ({
  getByomProviderKeyStatus: vi.fn(),
  setByomProviderKey: vi.fn(),
  clearByomProviderKey: vi.fn(),
}));
vi.mock('@/api/system/providerKeys', () => providerKeys);
const settings = vi.hoisted(() => ({ getAppSettingsBulk: vi.fn() }));

vi.mock('@/api/system/settings', () => ({
  getAppSetting: vi.fn().mockResolvedValue(null),
  getAppSettingsBulk: settings.getAppSettingsBulk,
  setAppSetting: vi.fn().mockResolvedValue(undefined),
  deleteAppSetting: vi.fn().mockResolvedValue(undefined),
}));

import { ByomApiKeyManager } from '../ByomApiKeyManager';

function qwenRow(): HTMLElement {
  const label = screen.getByText('Qwen Cloud');
  return label.closest('.rounded-card') as HTMLElement;
}

describe('ByomApiKeyManager Qwen key row', () => {
  beforeEach(() => {
    qwen.getQwenStatus.mockReset().mockResolvedValue({ configured: false });
    qwen.setQwenCredentials.mockReset();
    qwen.clearQwenCredentials.mockReset();
    settings.getAppSettingsBulk.mockReset().mockResolvedValue({});
    providerKeys.getByomProviderKeyStatus.mockReset().mockResolvedValue({ ollama: false, litellm: false });
    providerKeys.setByomProviderKey.mockReset().mockResolvedValue(undefined);
    providerKeys.clearByomProviderKey.mockReset().mockResolvedValue(undefined);
  });

  it('shows an error badge when the keyring refuses the key', async () => {
    // invokeWithTimeout rejects with a serialized AppError object, not an Error.
    qwen.setQwenCredentials.mockRejectedValue({ error: 'keyring unavailable', kind: 'Internal' });
    render(<ByomApiKeyManager />);
    await waitFor(() => expect(qwen.getQwenStatus).toHaveBeenCalled());

    const row = qwenRow();
    const input = row.querySelector('input') as HTMLInputElement;
    fireEvent.change(input, { target: { value: 'sk-test-key' } });
    fireEvent.keyDown(input, { key: 'Enter' });

    await waitFor(() => expect(qwen.setQwenCredentials).toHaveBeenCalledWith('sk-test-key'));
    await waitFor(() => expect(row).toHaveTextContent('Error'));
    // The secret never reaches the rendered row.
    expect(row.textContent).not.toContain('keyring unavailable');
  });

  it('shows no error badge after a successful save', async () => {
    qwen.setQwenCredentials.mockResolvedValue(undefined);
    render(<ByomApiKeyManager />);
    await waitFor(() => expect(qwen.getQwenStatus).toHaveBeenCalled());

    const row = qwenRow();
    const input = row.querySelector('input') as HTMLInputElement;
    fireEvent.change(input, { target: { value: 'sk-test-key' } });
    fireEvent.keyDown(input, { key: 'Enter' });

    await waitFor(() => expect(row).toHaveTextContent('Stored'));
    expect(row).not.toHaveTextContent('Error');
  });

  it('labels a stored url copy control through the catalog', async () => {
    settings.getAppSettingsBulk.mockResolvedValue({ litellm_base_url: 'http://localhost:4000' });
    render(<ByomApiKeyManager />);
    // common.copy, the same key the shared CopyButton uses - not a literal.
    expect(await screen.findByRole('button', { name: 'Copy' })).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: 'Copy value' })).not.toBeInTheDocument();
  });
});

describe('ByomApiKeyManager Ollama / LiteLLM keys are write-only', () => {
  function row(label: string): HTMLElement {
    return screen.getByText(label).closest('.rounded-card') as HTMLElement;
  }

  beforeEach(() => {
    qwen.getQwenStatus.mockReset().mockResolvedValue({ configured: false });
    settings.getAppSettingsBulk.mockReset().mockResolvedValue({ litellm_base_url: null });
    providerKeys.getByomProviderKeyStatus.mockReset().mockResolvedValue({ ollama: true, litellm: false });
    providerKeys.setByomProviderKey.mockReset().mockResolvedValue(undefined);
    providerKeys.clearByomProviderKey.mockReset().mockResolvedValue(undefined);
  });

  it('never asks the settings store for a key, and shows a stored key as Stored only', async () => {
    render(<ByomApiKeyManager />);
    await waitFor(() => expect(row('Ollama')).toHaveTextContent('Stored'));
    const requested = settings.getAppSettingsBulk.mock.calls.flat(2);
    expect(requested).not.toContain('ollama_api_key');
    expect(requested).not.toContain('litellm_master_key');
    // No copy or reveal of a stored key: the page never holds it.
    expect(within(row('Ollama')).queryByRole('button', { name: 'Copy' })).toBeNull();
  });

  it('saves a typed LiteLLM key to the keyring', async () => {
    render(<ByomApiKeyManager />);
    await waitFor(() => expect(providerKeys.getByomProviderKeyStatus).toHaveBeenCalled());
    const litellm = row('LiteLLM Master Key');
    const input = await waitFor(() => {
      const el = litellm.querySelector('input');
      expect(el).not.toBeNull();
      return el as HTMLInputElement;
    });
    fireEvent.change(input, { target: { value: 'sk-lite' } });
    fireEvent.keyDown(input, { key: 'Enter' });
    await waitFor(() => expect(providerKeys.setByomProviderKey).toHaveBeenCalledWith('litellm', 'sk-lite'));
    await waitFor(() => expect(litellm).toHaveTextContent('Stored'));
  });
});
