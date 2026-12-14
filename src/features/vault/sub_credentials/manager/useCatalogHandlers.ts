import { useCallback, useEffect, useRef } from 'react';
import { useCredentialOAuth } from '@/features/vault/shared/hooks/useCredentialOAuth';
import { useUniversalOAuth } from '@/hooks/design/oauth/useUniversalOAuth';
import { OAUTH_FIELD } from '@/features/vault/sub_catalog/components/design/CredentialDesignHelpers';
import { useCredentialHealth } from '@/features/vault/shared/hooks/health/useCredentialHealth';
import { isUniversalOAuthConnector, getOAuthProviderId, getOAuthScopes } from '@/lib/utils/platform/connectors';
import type { ConnectorDefinition } from '@/lib/types/types';
import type { CredentialViewState } from '@/features/vault/shared/hooks/useCredentialViewFSM';
import type { CredentialViewAction } from '@/features/vault/shared/hooks/useCredentialViewFSM';
import { usePostSaveResourcePicker } from '@/features/vault/sub_credentials/components/picker/usePostSaveResourcePicker';
import { silentCatch } from '@/lib/silentCatch';
import { getActiveTranslations } from '@/i18n/useTranslation';

interface CatalogFormData {
  connector: ConnectorDefinition;
  credentialName: string;
  fields: { key: string; label: string; placeholder?: string; secret?: boolean }[];
  isGoogle: boolean;
}

interface CatalogHandlersOptions {
  viewState: CredentialViewState;
  dispatch: React.Dispatch<CredentialViewAction>;
  catalogFormData: CatalogFormData | null;
  credentialSearch: string;
  setCredentialSearch: (v: string) => void;
  setError: (v: string | null) => void;
  /**
   * `healthcheck_passed` is a REQUEST for the backend's own post-create probe,
   * never proof: `create_credential` stamps the health ledger only from that
   * probe's result.
   */
  createCredential: (input: { name: string; service_type: string; data: object; healthcheck_passed?: boolean }) => Promise<string>;
  fetchCredentials: () => Promise<void>;
}

export function useCatalogHandlers({
  viewState,
  dispatch,
  catalogFormData,
  credentialSearch,
  setCredentialSearch,
  setError,
  createCredential,
  fetchCredentials,
}: CatalogHandlersOptions) {
  // Healthcheck for catalog (from-template) flow
  const templateHealth = useCredentialHealth({
    mode: 'preview',
    serviceType: viewState.view === 'catalog-form' ? viewState.connector.name : null,
  });

  // Resource scope picker — global host renders the modal, this handler just
  // dispatches into the store. Survives the GO_LIST view transition that
  // unmounts the form after save.
  const { promptIfScoped } = usePostSaveResourcePicker();

  const handleOAuthSuccess = useCallback(async ({ credentialData }: { credentialData: Record<string, string> }) => {
    if (!catalogFormData) return;
    // Populate the form with the OAuth session ref + scope metadata so the
    // user can test and confirm before saving (tokens stay server-side).
    dispatch({ type: 'SET_OAUTH_VALUES', values: credentialData });
  }, [catalogFormData, dispatch]);

  const handleOAuthError = useCallback((message: string) => {
    setError(message);
  }, [setError]);

  const oauth = useCredentialOAuth({
    onSuccess: handleOAuthSuccess,
    onError: handleOAuthError,
  });

  const universalOAuth = useUniversalOAuth();

  // Populate form with the universal OAuth session ref for
  // healthcheck/confirmation (tokens are redeemed server-side at save time).
  // Deps are the stable primitives (completedAt/valuesVersion) — NOT the
  // `universalOAuth` object, whose identity changes every render and would
  // re-dispatch SET_OAUTH_VALUES in an infinite loop. `getValues` is a
  // stable ref-backed function.
  const getUniversalOAuthValues = universalOAuth.getValues;
  useEffect(() => {
    if (!universalOAuth.completedAt || !catalogFormData) return;
    const values = getUniversalOAuthValues();
    if (!values[OAUTH_FIELD.SESSION_REF]) return;
    dispatch({ type: 'SET_OAUTH_VALUES', values });
  }, [catalogFormData, dispatch, universalOAuth.completedAt, universalOAuth.valuesVersion, getUniversalOAuthValues]);

  const handlePickType = useCallback((connector: ConnectorDefinition) => {
    oauth.reset();
    universalOAuth.reset();
    dispatch({ type: 'PICK_CONNECTOR', connector, parentSearch: credentialSearch });
  }, [credentialSearch, dispatch, oauth, universalOAuth]);

  // The form has no saving state of its own (onCreateCredential is fire and
  // forget), so a second click during the create IPC, or while the scope picker
  // is open over the still-mounted form, minted a duplicate credential.
  const creatingRef = useRef(false);

  const createCredentialOnce = async (values: Record<string, string>) => {
    if (!catalogFormData) return;
    const name = catalogFormData.credentialName.trim() || `${catalogFormData.connector.label} Credential`;
    const serviceType = catalogFormData.connector.name;
    setError(null);
    let newCredId: string;
    try {
      newCredId = await createCredential({
        name,
        service_type: serviceType,
        data: values,
        // Always ask the backend to probe the new row (fire-and-forget on its
        // side). Without it a key the user just tested sat at "untested"; an
        // unprobeable connector comes back `unverifiable`, the honest state.
        healthcheck_passed: true,
      });
    } catch {
      setError(getActiveTranslations().vault.manager.create_failed);
      return;
    }
    // The credential exists from here on (the store already appended it).
    // A failed list refresh or scope prompt must not read as a failed create:
    // that left the form open and a second Save made a duplicate credential.
    await fetchCredentials().catch(silentCatch('useCatalogHandlers:refreshAfterCreate'));
    // Prompt for scope BEFORE GO_LIST so the catalog form stays mounted
    // (visually obscured by the picker) until the user commits or skips.
    // The global ResourcePickerHost would handle this either way, but
    // keeping the flow here is clearer: form save → scope → list.
    await promptIfScoped({ credentialId: newCredId, serviceType })
      .catch(silentCatch('useCatalogHandlers:scopePromptAfterCreate'));
    dispatch({ type: 'GO_LIST' });
    setCredentialSearch('');
  };

  const handleCreateCredential = async (values: Record<string, string>) => {
    if (creatingRef.current) return;
    creatingRef.current = true;
    try {
      await createCredentialOnce(values);
    } finally {
      creatingRef.current = false;
    }
  };

  const handleCliSaved = async () => {
    await fetchCredentials();
    dispatch({ type: 'GO_LIST' });
    setCredentialSearch('');
  };

  const handleTemplateOAuthConsent = (values: Record<string, string>) => {
    if (!catalogFormData) return;
    setError(null);
    const connector = catalogFormData.connector;
    if (isUniversalOAuthConnector(connector)) {
      const providerId = getOAuthProviderId(connector) ?? 'custom';
      const scopes = getOAuthScopes(connector);
      universalOAuth.startConsent({
        providerId,
        clientId: values.client_id ?? '',
        clientSecret: values.client_secret,
        scopes: scopes.length > 0 ? scopes : undefined,
      });
    } else {
      oauth.startConsent(connector.name, values);
    }
  };

  const handleTemplateHealthcheck = async (values: Record<string, string>) => {
    if (!catalogFormData) return;
    await templateHealth.checkPreview(catalogFormData.connector.name, values);
  };

  const handleAutoSetup = useCallback(() => {
    if (!catalogFormData) return;
    dispatch({ type: 'GO_AUTO_SETUP', connector: catalogFormData.connector });
  }, [catalogFormData, dispatch]);

  const handleDesktopDetect = useCallback(() => {
    dispatch({ type: 'GO_ADD_DESKTOP' });
  }, [dispatch]);

  return {
    oauth,
    universalOAuth,
    templateHealth,
    handlePickType,
    handleCreateCredential,
    handleCliSaved,
    handleTemplateOAuthConsent,
    handleTemplateHealthcheck,
    handleAutoSetup,
    handleDesktopDetect,
  };
}
