import { Zap, Loader2 } from 'lucide-react';
import { useCredentialHealth } from '@/features/vault/shared/hooks/health/useCredentialHealth';
import { HealthProbeBanner } from '@/features/vault/shared/playground/tabs/HealthProbeBanner';
import { useTranslation } from '@/i18n/useTranslation';
import Button from '@/features/shared/components/buttons/Button';

/** Inline test-connection widget reused in empty/unsupported states. */
export function TestConnectionButton({ credentialId }: { credentialId: string }) {
  const { result, isHealthchecking, checkStored } = useCredentialHealth(credentialId);
  const { t } = useTranslation();
  const db = t.vault.databases;

  return (
    <div className="flex flex-col items-center gap-3">
      <Button
        type="button"
        onClick={checkStored}
        disabled={isHealthchecking}
        variant="accent"
        tone="highlight"
        size="md"
        icon={isHealthchecking ? (
          <Loader2 className="w-3.5 h-3.5 animate-spin" />
        ) : (
          <Zap className="w-3.5 h-3.5" />
        )}
      >
        {isHealthchecking ? db.testing : db.test_connection}
      </Button>

      {/* The vault's typed probe banner: "could not reach" and "could not
          verify" are not a rejected key, so they never paint red or green. */}
      {result && !isHealthchecking && (
        <div className="max-w-xs">
          <HealthProbeBanner result={result} onRetry={checkStored} />
        </div>
      )}
    </div>
  );
}
