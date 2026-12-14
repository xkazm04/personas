import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, waitFor } from "@testing-library/react";

// A failed build start rolls back the draft persona it created, and only that:
// re-opening an existing draft and pressing Build must never delete it.

const handleGenerate = vi.fn();
vi.mock("@/features/agents/components/matrix/useBuild", () => ({
  useBuild: () => ({
    handleGenerate,
    isBuilding: false,
    buildPhase: null,
    pendingQuestions: [],
    pendingAnswerCount: 0,
    buildError: null,
    handleSubmitAnswers: vi.fn(),
  }),
}));
vi.mock("@/features/agents/components/matrix/useLifecycle", () => ({
  useLifecycle: () => ({ handlePromote: vi.fn(), handleStartTest: vi.fn() }),
}));

const layoutProps: { current: Record<string, unknown> | null } = { current: null };
vi.mock("@/features/agents/sub_glyph/contactSheet/dial/SchematicDialLayout", () => ({
  SchematicDialLayout: (props: Record<string, unknown>) => {
    layoutProps.current = props;
    return null;
  },
}));
vi.mock("@/features/agents/components/matrix/PromoteReceiptCard", () => ({ PromoteReceiptCard: () => null }));
vi.mock("@/features/agents/components/matrix/BuildTemplateSuggestion", () => ({ BuildTemplateSuggestion: () => null }));
vi.mock("@/features/templates/sub_generated/adoption/AdoptionWizardModal", () => ({ default: () => null }));
vi.mock("@/features/templates/sub_generated/adoption/chronology/useUseCaseChronology", () => ({
  useUseCaseChronology: () => [],
}));
vi.mock("@/features/shared/components/layout/ContentLayout", () => ({ ContentHeader: () => null }));
vi.mock("@/api/agents/personas", () => ({
  updatePersona: vi.fn(async () => ({})),
  buildUpdateInput: (x: unknown) => x,
  getPersona: vi.fn(async () => ({ id: "p-existing", notification_channels: null })),
}));
vi.mock("@/api/overview/reviews", () => ({ getDesignReview: vi.fn(async () => null) }));
vi.mock("@/api/agents/buildSession", () => ({ cancelBuildSession: vi.fn(async () => {}) }));

// The entry reaches the overview store through dynamic imports, which a
// vi.mock of the specifier does not reliably intercept; stub the real store's
// actions instead.
const processEnded = vi.fn();

let agentState: Record<string, unknown> = {};
vi.mock("@/stores/agentStore", () => {
  const useAgentStore = Object.assign(
    (sel: (s: Record<string, unknown>) => unknown) => sel(agentState),
    { getState: () => agentState },
  );
  return { useAgentStore };
});

let systemState: Record<string, unknown> = {};
vi.mock("@/stores/systemStore", () => {
  const useSystemStore = Object.assign(
    (sel: (s: Record<string, unknown>) => unknown) => sel(systemState),
    { getState: () => systemState },
  );
  return { useSystemStore };
});
vi.mock("@/stores/tourStore", () => {
  const state = { tourActive: false };
  return { useTourStore: Object.assign((sel: (s: typeof state) => unknown) => sel(state), { getState: () => state }) };
});

import { UnifiedBuildEntry } from "../UnifiedBuildEntry";
import { useOverviewStore } from "@/stores/overviewStore";

const deletePersona = vi.fn(async () => {});
const createPersona = vi.fn(async () => ({ id: "p-fresh" }));
const removeBuildSession = vi.fn();

function setup(buildPersonaId: string | null) {
  const personaId = buildPersonaId ?? "p-fresh";
  agentState = {
    buildPersonaId,
    createPersona,
    deletePersona,
    buildSessions: { "sess-1": { personaId } },
    removeBuildSession,
    resetBuildSession: vi.fn(),
    buildSessionId: null,
    buildPhase: null,
    buildDraft: null,
    buildWorkflowJson: null,
    buildParserResultJson: null,
    buildWorkflowName: null,
  };
  // Athena's auto-launch prefill fires handleLaunch on mount: the same
  // function the Build button calls.
  systemState = {
    athenaPrefill: { intent: "Summarise my inbox every morning", autoLaunch: true },
    setAthenaPrefill: vi.fn(),
    setActiveBuildIntent: vi.fn(),
    onboardingActive: false,
    setupGoal: "",
  };
}

describe("UnifiedBuildEntry launch rollback", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    layoutProps.current = null;
    useOverviewStore.setState({ processStarted: vi.fn(), processEnded, updateProcessStatus: vi.fn() });
    handleGenerate.mockRejectedValue(new Error("workflow import too large"));
  });

  it("a failed start on a re-opened existing draft does not delete that draft", async () => {
    setup("p-existing");
    render(<UnifiedBuildEntry />);
    await waitFor(() => expect(handleGenerate).toHaveBeenCalled());
    await waitFor(() => expect(layoutProps.current?.launchError).toBe("workflow import too large"));
    expect(createPersona).not.toHaveBeenCalled();
    expect(deletePersona).not.toHaveBeenCalled();
    expect(removeBuildSession).toHaveBeenCalledWith("sess-1");
    await waitFor(() => expect(processEnded).toHaveBeenCalledWith("agent_build", "failed", "p-existing"));
  });

  it("a failed start on a fresh create still rolls the new draft back", async () => {
    setup(null);
    render(<UnifiedBuildEntry />);
    await waitFor(() => expect(handleGenerate).toHaveBeenCalled());
    await waitFor(() => expect(deletePersona).toHaveBeenCalledWith("p-fresh"));
    expect(removeBuildSession).toHaveBeenCalledWith("sess-1");
    await waitFor(() => expect(processEnded).toHaveBeenCalledWith("agent_build", "failed", "p-fresh"));
  });
});
