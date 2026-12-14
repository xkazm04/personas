/**
 * Agent domain store -- personas, tools, executions, tests, lab, mini-player,
 * health-checks, budget enforcement, and the report feedback chat.
 */
import { create } from "zustand";
import { persist } from "zustand/middleware";
import { createCoreState, type AgentStore } from "./storeTypes";
import { createDedupedJSONStorage } from "./util/dedupedStorage";

import { createPersonaSlice } from "./slices/agents/personaSlice";
import { createToolSlice } from "./slices/agents/toolSlice";
import { createExecutionSlice } from "./slices/agents/executionSlice";
import { createTestSlice } from "./slices/agents/testSlice";
import { createLabSlice } from "./slices/agents/labSlice";
import { createMiniPlayerSlice } from "./slices/agents/miniPlayerSlice";
import { createHealthCheckSlice } from "./slices/agents/healthCheckSlice";
import { createBudgetEnforcementSlice } from "./slices/agents/budgetEnforcementSlice";
import { createBackgroundChatSlice } from "./slices/agents/backgroundChatSlice";
import { createMatrixBuildSlice } from "./slices/agents/matrixBuildSlice";

export const useAgentStore = create<AgentStore>()(
  persist(
    (...a) => ({
      ...createCoreState(),
      ...createPersonaSlice(...a),
      ...createToolSlice(...a),
      ...createExecutionSlice(...a),
      ...createTestSlice(...a),
      ...createLabSlice(...a),
      ...createMiniPlayerSlice(...a),
      ...createHealthCheckSlice(...a),
      ...createBudgetEnforcementSlice(...a),
      ...createBackgroundChatSlice(...a),
      ...createMatrixBuildSlice(...a),
    }),
    {
      name: "persona-ui-agents",
      storage: createDedupedJSONStorage(),
      partialize: (state) => ({
        selectedPersonaId: state.selectedPersonaId,
      }),
      version: 1,
      // No shape change yet — the hook exists so the NEXT one has somewhere to
      // live instead of silently discarding every persisted selection.
      migrate: (persisted) => persisted,
      // Rehydrate NARROWLY: only the key `partialize` writes is taken from the
      // blob. Spreading the whole persisted object over current state (as this
      // did until 2026-09-17) let an older full-store blob - or a
      // quota-truncated one - rehydrate transient fields such as `isLoading`
      // as truth. A blob an older build wrote still carries the retired persona
      // chat's `activeChatSessionId` and `chatMode`; they are ignored here, so
      // it hydrates and they fall out on the next write.
      merge: (persisted, current) => {
        // INVARIANT for the cast: the blob came back through JSON.parse from a
        // build that may be older than this one, so every field is checked
        // before it is taken.
        const p = persisted as Partial<typeof current> | undefined;
        return {
          ...current,
          ...(typeof p?.selectedPersonaId === 'string' || p?.selectedPersonaId === null
            ? { selectedPersonaId: p.selectedPersonaId }
            : {}),
        };
      },
    },
  ),
);
