import { getExecutionLogLines } from '@/api/agents/executions';

/** Page size — matches `get_execution_log_lines`' own default page. */
export const REPLAY_PAGE_SIZE = 500;

/**
 * Ceiling on replayed lines. Matches `RECOVERY_MAX_LINES` (session recovery)
 * and the terminal sink's `MAX_TERMINAL_LINES`; it is also the loop's liveness
 * guarantee should a backend return a full page forever.
 */
export const REPLAY_MAX_LINES = 10_000;

/**
 * A run's stamped stdout, paged FORWARD from offset 0 until a short page (the
 * command's end-of-stream signal) or the cap. A single 500-line page replayed
 * only the first 500 lines of a longer run and reported `totalLines` as 500.
 * Stamped by default: the timeline places each line at the time it was
 * written. The run detail's log viewer reads the same pages unstamped
 * (`stamped = false`), as the log reads on disk.
 *
 * A result of exactly `REPLAY_MAX_LINES` lines means the log may go on past
 * the ceiling; callers that show or copy it must say so.
 */
export async function fetchReplayLines(execId: string, personaId: string, stamped = true): Promise<string[]> {
  const all: string[] = [];
  for (let offset = 0; offset < REPLAY_MAX_LINES; offset += REPLAY_PAGE_SIZE) {
    const page = stamped
      ? await getExecutionLogLines(execId, personaId, offset, REPLAY_PAGE_SIZE, true)
      : await getExecutionLogLines(execId, personaId, offset, REPLAY_PAGE_SIZE);
    all.push(...page);
    if (page.length < REPLAY_PAGE_SIZE) break;
  }
  return all.length > REPLAY_MAX_LINES ? all.slice(0, REPLAY_MAX_LINES) : all;
}
