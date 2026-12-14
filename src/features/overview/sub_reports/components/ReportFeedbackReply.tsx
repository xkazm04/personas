import type { ReactNode } from 'react';
import { MessageSquare } from 'lucide-react';
import { RichMarkdown } from '@/features/shared/components/editors/RichMarkdown';
import { useTranslation } from '@/i18n/useTranslation';
import { resolveError } from '@/lib/errors/errorRegistry';
import type { FeedbackReplyView } from '../libs/useFeedbackReply';

/**
 * The agent's answer to "improve with feedback", shown on the report that
 * asked so the question and the answer stay together. Notifications for a
 * feedback chat open this report.
 */
export function ReportFeedbackReply({ view }: { view: FeedbackReplyView }) {
  const { t, tx } = useTranslation();
  const r = t.overview.reports_view;
  if (view.kind === 'none') return null;

  let body: ReactNode;
  if (view.kind === 'running') {
    body = <p className="typo-body text-ink-2">{r.feedback_reply_running}</p>;
  } else if (view.kind === 'awaiting') {
    body = <p className="typo-body text-ink-2">{r.feedback_reply_none_yet}</p>;
  } else if (view.kind === 'failed') {
    const reason = view.terminalStatus
      ? tx(r.feedback_reply_failed_status, { status: view.terminalStatus })
      : resolveError(view.errorMessage).message;
    body = (
      <div role="alert" className="space-y-1">
        <p className="typo-body text-status-error">{r.feedback_reply_failed}</p>
        <p className="typo-body text-ink-2">{reason}</p>
      </div>
    );
  } else {
    body = <RichMarkdown content={view.text} variant="card" />;
  }

  return (
    <div data-testid="report-feedback-reply" className="rounded-card border border-hair bg-surface-1 px-5 py-4 mt-3">
      <p className="flex items-center gap-2 typo-eyebrow text-ink-2 mb-2">
        <MessageSquare className="w-3.5 h-3.5" />
        {r.feedback_reply_heading}
      </p>
      {body}
    </div>
  );
}
