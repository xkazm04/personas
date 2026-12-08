import { invokeWithTimeout as invoke } from '@/lib/tauriInvoke';

/**
 * BYOM provider keys (Ollama Cloud API key, LiteLLM master key).
 *
 * Like the Qwen key, these live in the OS keyring. They are write-only from
 * here: `get_byom_provider_key_status` reports whether each key is stored and
 * never returns a key.
 */
export type ByomKeyProvider = 'ollama' | 'litellm';

export interface ByomProviderKeyStatus {
  ollama: boolean;
  litellm: boolean;
}

export const getByomProviderKeyStatus = () =>
  invoke<ByomProviderKeyStatus>('get_byom_provider_key_status');

export const setByomProviderKey = (provider: ByomKeyProvider, apiKey: string) =>
  invoke<void>('set_byom_provider_key', { provider, apiKey });

export const clearByomProviderKey = (provider: ByomKeyProvider) =>
  invoke<void>('clear_byom_provider_key', { provider });
