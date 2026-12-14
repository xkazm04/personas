import { useState, useCallback, useEffect, useId, useMemo, useRef } from 'react';
import { Eye, EyeOff, Trash2, Check, X, Loader2, Copy } from 'lucide-react';
import { getAppSetting, getAppSettingsBulk, setAppSetting, deleteAppSetting } from '@/api/system/settings';
import { getQwenStatus, setQwenCredentials, clearQwenCredentials } from '@/api/system/qwen';
import {
  getByomProviderKeyStatus, setByomProviderKey, clearByomProviderKey, type ByomKeyProvider,
} from '@/api/system/providerKeys';
import { PasswordToggleField } from '@/features/shared/components/forms/PasswordToggleField';
import Button from '@/features/shared/components/buttons/Button';
import { useKeyedCopyFlag } from '@/hooks/utility/interaction/useKeyedCopyFlag';
import { SectionHeading } from '@/features/shared/components/layout/SectionHeading';
import { StatusBadge } from '@/features/shared/components/display/StatusBadge';
import { InlineErrorBanner } from '@/features/shared/components/feedback/InlineErrorBanner';
import { ConfirmDialog } from '@/features/shared/components/feedback/ConfirmDialog';
import { useTranslation } from '@/i18n/useTranslation';
import { createLogger } from '@/lib/log';
import { silentCatch } from '@/lib/silentCatch';
import { secretSafeErrorCode } from '../libs/secretSafeError';

const logger = createLogger('ByomApiKeyManager');

// Backend IPC errors can include the rejected payload (the secret) in their message.
// Never surface raw error messages or values from this module — they would leak to
// Sentry, browser console, or React error boundaries. Log only the settings key.
function logSecretSafeError(op: string, settingsKey: string, err: unknown): void {
  logger.error(`${op} failed`, { settingsKey, code: secretSafeErrorCode(err) });
}

/** Definition of a provider API key entry that maps to a backend settings_key. */
type ProviderLabelKey = 'provider_litellm_base_url_label';
type ProviderDescriptionKey = 'provider_litellm_base_url_description';

interface ProviderKeyDef {
  /** The settings key used in the app_settings table. */
  settingsKey: string;
  /** i18n key on t.settings.byom for the provider label. */
  labelKey: ProviderLabelKey;
  /** i18n key on t.settings.byom for the description shown below the label. */
  descriptionKey: ProviderDescriptionKey;
  /** Whether this is a URL field rather than a secret key. */
  isUrl?: boolean;
  /** Placeholder text — technical example, not translated. */
  placeholder: string;
}

// Only non-secret settings remain here. The Ollama and LiteLLM keys are
// keyring-backed and write-only (KeyringKeyRow), like the Qwen key: the page
// never receives a stored key back, it only learns whether one is stored.
const PROVIDER_KEYS: ProviderKeyDef[] = [
  {
    settingsKey: 'litellm_base_url',
    labelKey: 'provider_litellm_base_url_label',
    descriptionKey: 'provider_litellm_base_url_description',
    isUrl: true,
    placeholder: 'http://localhost:4000',
  },
];

/** Keyring-backed provider key row config (Ollama, LiteLLM). */
function providerKeyRow(provider: ByomKeyProvider) {
  return {
    logKey: `${provider}-provider-key`,
    loadConfigured: () => getByomProviderKeyStatus().then((st) => st[provider]),
    save: (v: string) => setByomProviderKey(provider, v),
    clear: () => clearByomProviderKey(provider),
  };
}
const OLLAMA_KEY_ROW = providerKeyRow('ollama');
const LITELLM_KEY_ROW = providerKeyRow('litellm');
const QWEN_KEY_ROW = {
  logKey: 'qwen-api-key',
  loadConfigured: () => getQwenStatus().then((st) => st.configured),
  save: (v: string) => setQwenCredentials(v),
  clear: () => clearQwenCredentials(),
};

/**
 * Honest naming: 'stored' means we verified the key round-trips through the
 * settings store. It does NOT mean the API endpoint is reachable or that the
 * key authenticates successfully — only a real network probe could prove
 * those, and we don't make one here. The visual treatment matches: a neutral
 * checkmark, not a green 'connected' indicator that lies about API health.
 */
type ConnectionState = 'idle' | 'testing' | 'stored' | 'error';

interface KeyEntry {
  def: ProviderKeyDef;
  value: string;
  savedValue: string;
  revealed: boolean;
  editing: boolean;
  connectionState: ConnectionState;
  lastUsed: string | null;
}

function maskValue(value: string, isUrl?: boolean): string {
  if (!value) return '';
  if (isUrl) return value;
  if (value.length <= 8) return '*'.repeat(value.length);
  return value.slice(0, 4) + '*'.repeat(Math.min(value.length - 8, 20)) + value.slice(-4);
}

export function ByomApiKeyManager() {
  const [entries, setEntries] = useState<KeyEntry[]>([]);
  const [loading, setLoading] = useState(true);
  const { t } = useTranslation();
  const s = t.settings.byom;

  // Per-row timer ids so a Test→navigate-away→remount sequence (or rapid
  // re-clicking the same row) doesn't leave dangling setTimeouts that
  // setState after unmount.
  const testTimersRef = useRef<Map<number, ReturnType<typeof setTimeout>>>(new Map());
  useEffect(() => {
    const timers = testTimersRef.current;
    return () => {
      for (const id of timers.values()) clearTimeout(id);
      timers.clear();
    };
  }, []);

  // Load all key values in a single bulk IPC instead of N parallel invokes.
  const settingsKeys = useMemo(() => PROVIDER_KEYS.map((def) => def.settingsKey), []);
  const [loadFailed, setLoadFailed] = useState(false);
  const [reloadNonce, setReloadNonce] = useState(0);
  useEffect(() => {
    let cancelled = false;
    // A rejected bulk read is NOT "no keys stored": it used to be mapped to {}
    // so every row rendered as unconfigured and an operator re-entered a key
    // that already existed. Keep the failure as its own state with a retry.
    getAppSettingsBulk(settingsKeys)
      .then((map) => {
        if (cancelled) return;
        const results: KeyEntry[] = PROVIDER_KEYS.map((def) => {
          const value = map[def.settingsKey] ?? null;
          return {
            def,
            value: value ?? '',
            savedValue: value ?? '',
            revealed: false,
            editing: false,
            connectionState: 'idle' as ConnectionState,
            lastUsed: null,
          };
        });
        setEntries(results);
        setLoadFailed(false);
        setLoading(false);
      })
      .catch((err) => {
        silentCatch('ByomApiKeyManager:getAppSettingsBulk')(err);
        if (cancelled) return;
        setLoadFailed(true);
        setLoading(false);
      });
    return () => { cancelled = true; };
  }, [settingsKeys, reloadNonce]);

  const retryLoad = useCallback(() => {
    setLoading(true);
    setLoadFailed(false);
    setReloadNonce((n) => n + 1);
  }, []);

  const updateEntry = useCallback((index: number, patch: Partial<KeyEntry>) => {
    setEntries((prev) => prev.map((e, i) => (i === index ? { ...e, ...patch } : e)));
  }, []);

  const handleSave = useCallback(async (index: number) => {
    const entry = entries[index];
    if (!entry) return;
    const value = entry.value.trim();
    // URL fields (LiteLLM Base URL): validate before persisting. Without this,
    // a typo'd URL ("htttp://...", missing scheme, raw host name) was saved as-is
    // and every subsequent provider request failed silently with a generic
    // network error — the user had no inline signal that the URL itself was
    // malformed. We accept only http(s) so file:// or javascript: URLs can't
    // reach the proxy code path either.
    if (value && entry.def.isUrl) {
      let parsed: URL | null;
      try { parsed = new URL(value); } catch { parsed = null; }
      if (!parsed || (parsed.protocol !== 'http:' && parsed.protocol !== 'https:')) {
        updateEntry(index, { connectionState: 'error' });
        return;
      }
    }
    try {
      if (value) {
        await setAppSetting(entry.def.settingsKey, value);
      } else {
        await deleteAppSetting(entry.def.settingsKey);
      }
      updateEntry(index, { savedValue: value, value, editing: false });
    } catch (err) {
      logSecretSafeError('save', entry.def.settingsKey, err);
      updateEntry(index, { connectionState: 'error' });
    }
  }, [entries, updateEntry]);

  const handleDelete = useCallback(async (index: number) => {
    const entry = entries[index];
    if (!entry) return;
    try {
      await deleteAppSetting(entry.def.settingsKey);
      updateEntry(index, { value: '', savedValue: '', editing: false, connectionState: 'idle' });
    } catch (err) {
      logSecretSafeError('delete', entry.def.settingsKey, err);
      updateEntry(index, { connectionState: 'error' });
    }
  }, [entries, updateEntry]);

  const handleCancel = useCallback((index: number) => {
    const entry = entries[index];
    if (!entry) return;
    updateEntry(index, { value: entry.savedValue, editing: false });
  }, [entries, updateEntry]);

  const handleTest = useCallback(async (index: number) => {
    const entry = entries[index];
    if (!entry || !entry.savedValue) return;
    updateEntry(index, { connectionState: 'testing' });
    try {
      const stored = await getAppSetting(entry.def.settingsKey);
      updateEntry(index, { connectionState: stored ? 'stored' : 'error' });
    } catch (err) {
      logSecretSafeError('test', entry.def.settingsKey, err);
      updateEntry(index, { connectionState: 'error' });
    }
    // Clear any prior timer for this row so rapid re-clicks don't stack
    // (the second click would otherwise reset to 'idle' after the FIRST
    // timer's remaining duration, not a fresh 4s).
    const timers = testTimersRef.current;
    const existing = timers.get(index);
    if (existing) clearTimeout(existing);
    const timerId = setTimeout(() => {
      timers.delete(index);
      updateEntry(index, { connectionState: 'idle' });
    }, 4000);
    timers.set(index, timerId);
  }, [entries, updateEntry]);

  return (
    <div className="space-y-4">
      <div className="rounded-modal border border-hair bg-card-bg p-4 space-y-3">
        <SectionHeading title={s.api_key_title} />
        <p className="typo-body text-foreground">
          {s.api_key_hint}
        </p>

        <div className="space-y-3">
          {loading ? (
            /* Cold load: chrome above (heading + hint) renders unconditionally;
               only the row region ghosts, delayed so a fast fetch never paints
               one. Geometry-matched to KeyEntryRow below. */
            <ByomKeyGhostRows />
          ) : loadFailed ? (
            <InlineErrorBanner severity="error" message={s.keys_load_failed} onRetry={retryLoad} />
          ) : (
            <>
              <KeyringKeyRow
                {...OLLAMA_KEY_ROW}
                label={s.provider_ollama_label}
                description={s.provider_ollama_description}
              />
              {entries.map((entry, index) => (
                <KeyEntryRow
                  key={entry.def.settingsKey}
                  entry={entry}
                  onToggleReveal={() => updateEntry(index, { revealed: !entry.revealed })}
                  onStartEdit={() => updateEntry(index, { editing: true, revealed: true })}
                  onChange={(value) => updateEntry(index, { value })}
                  onSave={() => handleSave(index)}
                  onCancel={() => handleCancel(index)}
                  onDelete={() => handleDelete(index)}
                  onTest={() => handleTest(index)}
                />
              ))}
              <KeyringKeyRow
                {...LITELLM_KEY_ROW}
                label={s.provider_litellm_master_key_label}
                description={s.provider_litellm_master_key_description}
              />
            </>
          )}
          {/* Qwen Cloud — keyring-backed (set_qwen_credentials), not app_settings. */}
          <KeyringKeyRow
            {...QWEN_KEY_ROW}
            label={s.provider_qwen_label}
            description={s.provider_qwen_description}
          />
        </div>
      </div>
    </div>
  );
}

// =============================================================================
// Keyring-backed, write-only key row (Qwen, Ollama, LiteLLM master key)
// =============================================================================

interface KeyringKeyRowProps {
  label: string;
  description: string;
  /** Settings-key-shaped name for secret-safe logs (never the value). */
  logKey: string;
  loadConfigured: () => Promise<boolean>;
  save: (value: string) => Promise<void>;
  clear: () => Promise<void>;
}

function KeyringKeyRow({ label, description, logKey, loadConfigured, save: saveKey, clear }: KeyringKeyRowProps) {
  const { t } = useTranslation();
  const s = t.settings.byom;
  const [configured, setConfigured] = useState(false);
  const [value, setValue] = useState('');
  const [editing, setEditing] = useState(false);
  const [busy, setBusy] = useState(false);
  // A failed keyring write or clear must say so: without this the row only
  // logged, so a refused key left the editor open with no signal and the user
  // could believe Qwen was configured. Same badge the settings-key rows use.
  const [failed, setFailed] = useState(false);
  const labelId = useId();

  useEffect(() => {
    let cancelled = false;
    loadConfigured()
      .then((c) => { if (!cancelled) setConfigured(c); })
      .catch((err) => {
        silentCatch(`ByomApiKeyManager:status:${logKey}`)(err);
        setConfigured(false);
      });
    return () => { cancelled = true; };
  }, [loadConfigured, logKey]);

  const save = useCallback(async () => {
    const v = value.trim();
    if (!v) return;
    setBusy(true);
    setFailed(false);
    try {
      await saveKey(v);
      setConfigured(true);
      setEditing(false);
      setValue('');
    } catch (err) {
      logSecretSafeError('save', logKey, err);
      setFailed(true);
    } finally {
      setBusy(false);
    }
  }, [value, saveKey, logKey]);

  const remove = useCallback(async () => {
    setBusy(true);
    setFailed(false);
    try {
      await clear();
      setConfigured(false);
      setValue('');
      setEditing(false);
    } catch (err) {
      logSecretSafeError('delete', logKey, err);
      setFailed(true);
    } finally {
      setBusy(false);
    }
  }, [clear, logKey]);

  const showEditor = editing || !configured;
  const [confirmingRemove, setConfirmingRemove] = useState(false);

  return (
    <div className="rounded-card border border-hair bg-surface-1 p-3 space-y-2">
      <div className="flex items-center justify-between">
        <div className="flex items-center gap-2">
          <span id={labelId} className="typo-body text-foreground">{label}</span>
          {failed && <ConnectionBadge state="error" />}
          {configured && (
            <span className="flex items-center gap-1 typo-caption px-1.5 py-0.5 rounded-input bg-surface-2 border border-hair text-foreground">
              <Check className="w-3 h-3" />
              {s.stored}
            </span>
          )}
        </div>
        {configured && !editing && (
          <Button
            type="button"
            onClick={() => setConfirmingRemove(true)}
            disabled={busy}
            variant="danger"
            size="icon-sm"
            tooltip={s.remove_key} aria-label={s.remove_key}
          >
            <Trash2 className="w-3.5 h-3.5" />
          </Button>
        )}
      </div>

      <p className="typo-caption text-foreground">{description}</p>

      {showEditor ? (
        <div className="flex items-center gap-2">
          <PasswordToggleField
            className="flex-1"
            inputClassName="w-full px-3 py-1.5 typo-code rounded-card bg-secondary/50 border border-primary/15
              text-foreground placeholder:text-ink-3 focus:outline-none focus:border-primary/40"
            value={value}
            onChange={(e) => setValue(e.target.value)}
            placeholder="sk-..."
            autoComplete="off"
            // Only when the person opened the editor, never on first render
            // (an unconfigured row shows the editor without being asked).
            autoFocus={editing}
            onKeyDown={(e) => {
              if (e.key === 'Enter' && value.trim()) void save();
              if (e.key === 'Escape') { setEditing(false); setValue(''); }
            }}
          />
          <Button
            type="button"
            onClick={() => void save()}
            disabled={!value.trim() || busy}
            variant="ghost"
            size="sm"
            tooltip={s.save_key_title}
          >
            {busy ? <Loader2 className="w-4 h-4 animate-spin" /> : <Check className="w-4 h-4" />}
          </Button>
        </div>
      ) : (
        // A real button (DW-55): the masked key was a click-only div, so the keyboard and
        // screen readers could never replace a stored key.
        <Button
          variant="ghost"
          size="sm"
          block
          onClick={() => setEditing(true)}
          aria-label={t.common.edit}
          aria-describedby={labelId}
          className="group p-0 hover:bg-transparent active:bg-transparent"
        >
          <span aria-hidden="true" className="flex-1 px-3 py-1.5 typo-code rounded-card border border-primary/10 bg-secondary/30
            group-hover:border-primary/20 transition-all min-h-[32px] flex items-center">
            <span className="text-foreground">{'•'.repeat(16)}</span>
          </span>
        </Button>
      )}
      {confirmingRemove && (
        <ConfirmDialog
          danger
          title={s.remove_key}
          body={t.common.confirm_destructive_cannot_undo}
          confirmLabel={s.remove_key}
          onConfirm={async () => {
            await remove();
            setConfirmingRemove(false);
          }}
          onCancel={() => setConfirmingRemove(false)}
        />
      )}
    </div>
  );
}

// =============================================================================
// Key Entry Row
// =============================================================================

function KeyEntryRow({
  entry,
  onToggleReveal,
  onStartEdit,
  onChange,
  onSave,
  onCancel,
  onDelete,
  onTest,
}: {
  entry: KeyEntry;
  onToggleReveal: () => void;
  onStartEdit: () => void;
  onChange: (value: string) => void;
  onSave: () => void;
  onCancel: () => void;
  onDelete: () => void | Promise<void>;
  onTest: () => void;
}) {
  const hasValue = !!entry.savedValue;
  const { copiedKey, copy } = useKeyedCopyFlag<string>();
  const isDirty = entry.value !== entry.savedValue;
  const { t } = useTranslation();
  const s = t.settings.byom;
  const [confirmingDelete, setConfirmingDelete] = useState(false);

  return (
    <div className="rounded-card border border-hair bg-surface-1 p-3 space-y-2">
      {/* Header row */}
      <div className="flex items-center justify-between">
        <div className="flex items-center gap-2">
          <span className="typo-body text-foreground">{s[entry.def.labelKey]}</span>
          <ConnectionBadge state={entry.connectionState} />
        </div>
        <div className="flex items-center gap-1.5">
          {hasValue && !entry.editing && (
            <Button
              type="button"
              onClick={onTest}
              disabled={entry.connectionState === 'testing'}
              variant="secondary"
              size="xs"
            >
              {entry.connectionState === 'testing' ? (
                <span className="flex items-center gap-1">
                  <Loader2 className="w-3 h-3 animate-spin" />
                  {s.testing}
                </span>
              ) : (
                s.verify
              )}
            </Button>
          )}
          {hasValue && !entry.editing && (
            <Button
              type="button"
              onClick={() => setConfirmingDelete(true)}
              variant="danger"
              size="icon-sm"
              tooltip={s.remove_key} aria-label={s.remove_key}
            >
              <Trash2 className="w-3.5 h-3.5" />
            </Button>
          )}
        </div>
      </div>

      <p className="typo-caption text-foreground">{s[entry.def.descriptionKey]}</p>

      {/* Value display / editor */}
      {entry.editing ? (
        <div className="flex items-center gap-2">
          {entry.def.isUrl ? (
            <input
              type="url"
              value={entry.value}
              onChange={(e) => onChange(e.target.value)}
              placeholder={entry.def.placeholder}
              className="flex-1 px-3 py-1.5 typo-code rounded-card bg-secondary/50 border border-primary/15
                text-foreground placeholder:text-ink-3 focus:outline-none focus:border-primary/40
                "
              autoFocus
              onKeyDown={(e) => {
                if (e.key === 'Enter' && isDirty) onSave();
                if (e.key === 'Escape') onCancel();
              }}
            />
          ) : (
            <PasswordToggleField
              className="flex-1"
              inputClassName="w-full px-3 py-1.5 typo-code rounded-card bg-secondary/50 border border-primary/15
                text-foreground placeholder:text-ink-3 focus:outline-none focus:border-primary/40
                "
              value={entry.value}
              onChange={(e) => onChange(e.target.value)}
              placeholder={entry.def.placeholder}
              autoFocus
              autoComplete="off"
              onKeyDown={(e) => {
                if (e.key === 'Enter' && isDirty) onSave();
                if (e.key === 'Escape') onCancel();
              }}
            />
          )}
          <Button
            type="button"
            onClick={onSave}
            disabled={!isDirty}
            variant="ghost"
            size="icon-sm"
            tooltip={s.save_key_title} aria-label={s.save_key_title}
          >
            <Check className="w-4 h-4" />
          </Button>
          <Button
            type="button"
            onClick={onCancel}
            variant="ghost"
            size="icon-sm"
            tooltip={s.cancel_key_title} aria-label={s.cancel_key_title}
          >
            <X className="w-4 h-4" />
          </Button>
        </div>
      ) : (
        <div
          onClick={onStartEdit}
          className="flex items-center gap-2 cursor-pointer group"
        >
          <div className="flex-1 px-3 py-1.5 typo-code rounded-card border border-primary/10 bg-secondary/30
            group-hover:border-primary/20 transition-all min-h-[32px] flex items-center">
            {hasValue ? (
              <span className="text-foreground">
                {entry.revealed ? entry.value : maskValue(entry.savedValue, entry.def.isUrl)}
              </span>
            ) : (
              <span className="text-foreground">{entry.def.placeholder}</span>
            )}
          </div>
          {hasValue && !entry.def.isUrl && (
            <Button
              type="button"
              onClick={(e) => {
                e.stopPropagation();
                onToggleReveal();
              }}
              aria-label={entry.revealed ? s.hide_key : s.reveal_key}
              pressed={entry.revealed}
              variant="ghost"
              size="sm"
              tooltip={entry.revealed ? s.hide_key : s.reveal_key}
            >
              {entry.revealed ? <EyeOff className="w-4 h-4" /> : <Eye className="w-4 h-4" />}
            </Button>
          )}
          {hasValue && (
            <Button
              type="button"
              onClick={(e) => {
                e.stopPropagation();
                copy('value', entry.savedValue);
              }}
              aria-label={copiedKey === 'value' ? t.common.copied : t.common.copy}
              variant="ghost"
              size="sm"
            >
              {copiedKey === 'value' ? <Check className="w-4 h-4 text-status-success" /> : <Copy className="w-4 h-4" />}
            </Button>
          )}
        </div>
      )}
      {confirmingDelete && (
        <ConfirmDialog
          danger
          title={s.remove_key}
          body={t.common.confirm_destructive_cannot_undo}
          confirmLabel={s.remove_key}
          onConfirm={async () => {
            await onDelete();
            setConfirmingDelete(false);
          }}
          onCancel={() => setConfirmingDelete(false)}
        />
      )}
    </div>
  );
}

// =============================================================================
// Connection Status Badge
// =============================================================================

function ConnectionBadge({ state }: { state: ConnectionState }) {
  const { t } = useTranslation();
  const s = t.settings.byom;
  if (state === 'idle') return null;

  if (state === 'testing') {
    return (
      <span className="flex items-center gap-1 typo-caption px-1.5 py-0.5 rounded-input text-status-warning">
        <Loader2 className="w-3 h-3 animate-spin" />
      </span>
    );
  }

  if (state === 'stored') {
    // Neutral indicator: confirms the key round-trips through storage. Not a
    // green 'connected' check — we did NOT contact the API. Previously this
    // used emerald visuals that misled users into thinking auth was verified.
    return (
      <span className="flex items-center gap-1 typo-caption px-1.5 py-0.5 rounded-input bg-surface-2 border border-hair text-foreground">
        <Check className="w-3 h-3" />
        {s.stored}
      </span>
    );
  }

  return (
    <StatusBadge
      variant="error"
      icon={<span className="w-1.5 h-1.5 rounded-full bg-status-error" />}
      className="typo-caption px-1.5 py-0.5 rounded-input"
    >
      {s.error}
    </StatusBadge>
  );
}

// =============================================================================
// Ghost rows — calm, geometry-matched placeholder for the cold-load state
// (KeyEntryRow's shape: header row + description line + value pill). Enters
// via `animate-fade-in` behind a staggered animation-delay starting at
// 120ms so a fast fetch never paints a single ghost.
// =============================================================================

function ByomKeyGhostRows() {
  return (
    <div className="space-y-3" aria-hidden="true">
      {[0, 1, 2].map((i) => (
        <div
          key={i}
          className="rounded-card border border-hair bg-surface-1 p-3 space-y-2 animate-fade-in"
          style={{ animationDelay: `${120 + i * 35}ms` }}
        >
          <span className="block h-3.5 w-40 rounded-interactive bg-primary/[0.06]" />
          <span className="block h-2.5 w-56 rounded-interactive bg-primary/[0.06]" />
          <span className="block h-8 w-full rounded-card bg-primary/[0.06]" />
        </div>
      ))}
    </div>
  );
}
