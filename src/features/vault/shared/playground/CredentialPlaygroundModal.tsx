import { useState, useEffect, useCallback, useMemo } from 'react';
import { motion } from 'framer-motion';
import { Eye, RotateCw, Globe, Server, History } from 'lucide-react';
import { Button } from '@/features/shared/components/buttons';
import { BaseModal } from '@/lib/ui/BaseModal';
import { useCredentialHealth } from '@/features/vault/shared/hooks/health/useCredentialHealth';
import { useGoogleOAuth } from '@/features/vault/shared/hooks/useGoogleOAuth';
import { useRotationTicker, formatCountdown } from '@/features/vault/shared/hooks/useRotationTicker';
import { isGoogleOAuthConnector } from '@/lib/utils/platform/connectors';
import { getRotationStatus } from '@/api/vault/rotation';
import type { RotationStatus } from '@/api/vault/rotation';
import type { CredentialMetadata, ConnectorDefinition } from '@/lib/types/types';
import { PlaygroundHeader } from './PlaygroundHeader';
import { PlaygroundTabContent } from './PlaygroundTabContent';
import { silentCatch } from '@/lib/silentCatch';
import { readCredentialHealthState } from '@/lib/credentials/healthState';
import { useTranslation } from '@/i18n/useTranslation';


type PlaygroundTab = 'overview' | 'executions' | 'api-explorer' | 'mcp-tools' | 'rotation';
interface TabDef { id: PlaygroundTab; icon: typeof Eye; }

function getAvailableTabs(connector: ConnectorDefinition | undefined): TabDef[] {
  const tabs: TabDef[] = [{ id: 'overview', icon: Eye }];
  tabs.push({ id: 'executions', icon: History });
  const category = connector?.category;
  if (category === 'custom' || (category && !['mcp', 'database'].includes(category))) {
    tabs.push({ id: 'api-explorer', icon: Globe });
  }
  if (category === 'mcp') tabs.push({ id: 'mcp-tools', icon: Server });
  tabs.push({ id: 'rotation', icon: RotateCw });
  return tabs;
}

interface CredentialPlaygroundModalProps {
  credential: CredentialMetadata;
  connector: ConnectorDefinition | undefined;
  onClose: () => void;
  onDelete: (id: string) => void;
}

export function CredentialPlaygroundModal({ credential, connector, onClose, onDelete }: CredentialPlaygroundModalProps) {
  const { t } = useTranslation();
  const tabs = useMemo(() => getAvailableTabs(connector), [connector]);
  // The strip was the one hardcoded-English row in a translated modal; all
  // five labels already had keys (the audit-log tab is labelled for what it
  // shows, the credential's history, not "Executions").
  const tabLabel: Record<PlaygroundTab, string> = {
    overview: t.vault.playground.tab_overview,
    executions: t.vault.features.history,
    'api-explorer': t.vault.playground.tab_api_explorer,
    'mcp-tools': t.vault.playground.tab_mcp_tools,
    rotation: t.vault.playground.tab_rotation,
  };
  const [activeTab, setActiveTab] = useState<PlaygroundTab>('overview');
  const [editError, setEditError] = useState<string | null>(null);
  const [rotationStatus, setRotationStatus] = useState<RotationStatus | null>(null);
  // False until the first status fetch resolves, so the rotation history can show
  // a skeleton on initial load without flashing on subsequent refreshes.
  const [rotationLoaded, setRotationLoaded] = useState(false);

  const health = useCredentialHealth(credential.id);
  const { result: healthcheckResult, isHealthchecking } = health;
  useRotationTicker();
  const rotationCountdown = formatCountdown(rotationStatus?.next_rotation_at, t.vault.rotation_section) ?? '';

  const googleOAuth = useGoogleOAuth({ onSuccess: () => setEditError(null), onError: (msg) => setEditError(msg) });

  const fetchRotationStatus = useCallback(async () => {
    try { const status = await getRotationStatus(credential.id); setRotationStatus(status); } catch (err) { silentCatch("features/vault/shared/playground/CredentialPlaygroundModal:catch1")(err); } finally { setRotationLoaded(true); }
  }, [credential.id]);

  useEffect(() => { fetchRotationStatus(); }, [fetchRotationStatus]);

  const isGoogleOAuthFlow = connector ? isGoogleOAuthConnector(connector, credential.service_type) : false;

  // The persisted fallback is not a live verdict: flag it stale so the banner
  // labels it as a stored result. Its typed state comes from the shared
  // resolver, never the bare boolean, which the backend sets to `true` for a
  // connector with no live probe (that read as "verified (stored)").
  const storedHealthState = readCredentialHealthState(credential);
  const effectiveHealthcheckResult = useMemo(() =>
    healthcheckResult ?? (storedHealthState === 'untested' ? null : {
      success: credential.healthcheck_last_success ?? storedHealthState === 'verified',
      message: credential.healthcheck_last_message ?? '',
      state: storedHealthState,
      isStale: true,
    }), [healthcheckResult, storedHealthState, credential.healthcheck_last_success, credential.healthcheck_last_message]);

  const handleOAuthConsent = useCallback((values: Record<string, string>) => {
    const extraScopes = values.scopes?.trim() ? values.scopes.trim().split(/\s+/) : undefined;
    setEditError(null);
    // Deliberately NOT bound to `credential.id`: the playground is where an
    // operator legitimately re-points a credential at a different Google
    // account. The account-bound flow (login hint + a server refusal on a
    // different account) belongs to the re-auth banner, whose whole job is to
    // restore the SAME binding. See ReauthEntryRow.
    googleOAuth.startConsent(connector?.name || credential.service_type, extraScopes);
  }, [connector?.name, credential.service_type, googleOAuth]);

  return (
    <BaseModal isOpen onClose={onClose} titleId="credential-playground-title" size="6xl" portal panelClassName="bg-background border border-hair rounded-card shadow-elevation-4 flex flex-col overflow-hidden h-[90vh]">
      <PlaygroundHeader credential={credential} connector={connector} onClose={onClose} />
      <div className="flex items-center gap-1 px-6 pt-3 border-b border-hair shrink-0">
        {tabs.map((tab) => {
          const Icon = tab.icon; const isActive = tab.id === activeTab;
          return (
            <Button key={tab.id} variant="ghost" size="sm"
              icon={<Icon className="w-3.5 h-3.5" />}
              onClick={() => setActiveTab(tab.id)}
              className={`relative ${isActive ? 'text-ink-1' : 'text-foreground hover:text-ink-2'}`}>
              {tabLabel[tab.id]}
              {isActive && <motion.div layoutId="playgroundTab" className="absolute bottom-0 left-0 right-0 h-0.5 bg-primary/60 rounded-full" transition={{ type: 'spring', stiffness: 500, damping: 30 }} />}
            </Button>
          );
        })}
      </div>
      <PlaygroundTabContent
        activeTab={activeTab} credential={credential} connector={connector}
        isGoogleOAuthFlow={isGoogleOAuthFlow} googleOAuth={googleOAuth}
        effectiveHealthcheckResult={effectiveHealthcheckResult} isHealthchecking={isHealthchecking}
        health={health} rotationStatus={rotationStatus} rotationCountdown={rotationCountdown}
        isLoadingHistory={!rotationLoaded}
        fetchRotationStatus={fetchRotationStatus} editError={editError} setEditError={setEditError}
        onOAuthConsent={handleOAuthConsent} onDelete={onDelete}
      />
    </BaseModal>
  );
}
