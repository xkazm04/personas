import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Monitor } from 'lucide-react';

import { ConfigurationPopup } from '@/features/overview/components/health/ConfigurationPopup';
import { ContentBody, ContentBox, ContentHeader } from '@/features/shared/components/layout/ContentLayout';
import { KitHost, Surface } from '@/features/shared/components/kit';
import { useAutoInstaller } from '@/hooks/utility/data/useAutoInstaller';
import { useTranslation } from '@/i18n/useTranslation';
import { silentCatch } from '@/lib/silentCatch';
import { useAuthStore } from '@/stores/authStore';

import { CrashLogsSection } from './CrashLogsSection';
import { FooterActions } from './FooterActions';
import type { HealthActionDeps } from './HealthActions';
import { LogDiskUsageSection } from './LogDiskUsageSection';
import { HealthMachineE } from './prototypes/HealthMachineE';
import { litellmFields, ollamaFields, OllamaFooter } from './popupFieldConfigs';
import { useHealthSections } from './useHealthSections';

/**
 * Home > System Check: the host of the "Machine" 2-layer layout (kit batch home-3).
 *
 * The owner's verdict on 2026-10-03 was "design unusable and that's why hidden behind a dev flag",
 * with the brief: layer 1 is a GRAPHICAL overview of each environment, layer 2 carries the
 * metadata and the action, and the header's re-run button comes out. Four studies (fusion, board,
 * spine, triage) and the dev-only switch between them were retired on 2026-12-08 once `machine`
 * was confirmed as System Check. This file owns the chrome and the install / auth / popup wiring.
 *
 * **The re-run button is gone from the header.** The panel already re-runs by itself on an auth
 * change (:below), on an install completing, on a saved Ollama key, on a saved LiteLLM
 * configuration and on an MCP registration. The one manual re-run that still earns its keep is
 * per environment, in layer 2, on the thing the operator just went and fixed - `HealthDetail`'s
 * "Check again", which calls `runSection` for that section alone.
 *
 * Every region here loads on its own fetch: six section cycles in `useHealthSections`, the log
 * stats in `LogDiskUsageSection`, the crash corpora in `CrashLogsSection`. Nothing waits on
 * anything else (`docs/design/overview-loading.md` law 6, adopted 2026-10-03).
 */
// The diagnostic this surface carries in a dev build -- the crash corpus -- is declared ONCE here rather than decided inside a render brace, which is the form
// `App.tsx:46-50` uses and the one the census rule `inline-dev-build-gate` asks for: the set of
// things a production build hides stays enumerable from the top of the module. In prod Vite
// replaces `import.meta.env.DEV` with `false`, so the branch folds away.
const SHOW_DIAGNOSTICS = import.meta.env.DEV;

export function SystemHealthPanel({ onNext }: { onNext?: () => void }) {
  const { t } = useTranslation();
  const board = useHealthSections();
  const loginWithGoogle = useAuthStore((s) => s.loginWithGoogle);
  const isAuthenticated = useAuthStore((s) => s.isAuthenticated);
  const authLoading = useAuthStore((s) => s.isLoading);
  const authError = useAuthStore((s) => s.error);
  const { nodeState, claudeState, install, cancel: cancelInstall } = useAutoInstaller();
  const [showOllamaPopup, setShowOllamaPopup] = useState(false);
  const [showLiteLLMPopup, setShowLiteLLMPopup] = useState(false);
  const mountedRef = useRef(false);
  const { runAll, runSection } = board;

  // Signing in or out changes what the account and cloud checks report.
  useEffect(() => {
    if (!mountedRef.current) {
      mountedRef.current = true;
      return;
    }
    runAll();
  }, [isAuthenticated, runAll]);

  // An install that just finished changes what the environment check reports; the backend needs a
  // moment to see the new binary on PATH, hence the delay the old panel also used.
  useEffect(() => {
    if (nodeState.phase !== 'completed' && claudeState.phase !== 'completed') return;
    const timer = setTimeout(() => { runSection('environment'); }, 3000);
    return () => clearTimeout(timer);
  }, [nodeState.phase, claudeState.phase, runSection]);

  const handleSignIn = useCallback(async () => {
    try {
      await loginWithGoogle();
    } catch (err) {
      silentCatch('features/overview/components/health/SystemHealthPanel:signIn')(err);
    }
  }, [loginWithGoogle]);

  const deps = useMemo<HealthActionDeps>(() => ({
    unavailable: board.anyFailed,
    nodeState,
    claudeState,
    install,
    cancelInstall,
    authLoading,
    authError,
    onSignIn: handleSignIn,
    onShowOllama: () => setShowOllamaPopup(true),
    onShowLiteLLM: () => setShowLiteLLMPopup(true),
    onMcpDone: () => runSection('local'),
  }), [board.anyFailed, nodeState, claudeState, install, cancelInstall, authLoading, authError, handleSignIn, runSection]);

  const checks = board.items;
  const hasNodeIssue = checks.some((i) => i.id === 'node' && i.status !== 'ok' && i.installable);
  const hasClaudeIssue = checks.some((i) => i.id === 'claude_cli' && i.status !== 'ok' && i.installable);
  const anyInstalling = nodeState.phase === 'downloading' || nodeState.phase === 'installing'
    || claudeState.phase === 'downloading' || claudeState.phase === 'installing';

  return (
    <ContentBox>
      <ContentHeader
        icon={<Monitor className="w-5 h-5 text-primary" />}
        iconColor="cyan"
        title={t.overview.system_health.title}
        subtitle={t.overview.system_health.subtitle}
      />

      <ContentBody centered>
        {/* NOT `compact` (doctrine 6c, consequence 3). Measured the same day with
            `scripts/style/kit-type-probe/`: a compact kit host renders every row token 11.1% to
            12.5% smaller than the same token outside it - `typo-body` is 13.20px in the app and
            11.55px here, at the default appearance setting. The tier is for dense tool lists; this
            is a diagnostic page the operator reads once and acts on, and it is the surface whose
            type the owner said "does not add". Taking it off is what lets the figure's callouts be
            labels at FULL type size, which is the whole mechanism that keeps text out of the
            drawing. */}
        <KitHost testId="system-check">
          <HealthMachineE board={board} deps={deps} />

          <Surface>
            {/* CrashLogsSection owns its own collapsible header and its own chrome, so wrapping it
                in a kit Section would print "Crash Logs" twice. It is DEV-only and out of this
                batch's scope; recorded as the one region of this surface still not kit-composed. */}
            {SHOW_DIAGNOSTICS && <CrashLogsSection />}
            <LogDiskUsageSection />
          </Surface>

          <FooterActions
            loading={!board.settled}
            ipcError={board.anyFailed}
            hasNodeIssue={hasNodeIssue}
            hasClaudeIssue={hasClaudeIssue}
            anyInstalling={anyInstalling}
            install={install}
            onNext={onNext}
          />
        </KitHost>

        {showOllamaPopup && (
          <ConfigurationPopup
            title={t.overview.system_health.ollama_title}
            subtitle={t.overview.system_health.ollama_subtitle}
            accent="emerald"
            fields={ollamaFields(t.overview.popup_fields)}
            saveLabel={t.overview.system_health.save_key}
            footerText={<OllamaFooter />}
            onClose={() => setShowOllamaPopup(false)}
            onSaved={() => { setShowOllamaPopup(false); runSection('agents'); }}
          />
        )}

        {showLiteLLMPopup && (
          <ConfigurationPopup
            title={t.overview.system_health.litellm_title}
            subtitle={t.overview.system_health.litellm_subtitle}
            accent="sky"
            fields={litellmFields(t.overview.popup_fields)}
            saveLabel={t.overview.system_health.save_configuration}
            footerText={t.overview.system_health.litellm_footer}
            onClose={() => setShowLiteLLMPopup(false)}
            onSaved={() => { setShowLiteLLMPopup(false); runSection('agents'); }}
          />
        )}
      </ContentBody>
    </ContentBox>
  );
}
