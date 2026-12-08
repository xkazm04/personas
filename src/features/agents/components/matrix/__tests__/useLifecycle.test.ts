import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { renderHook, act } from "@testing-library/react";
import { useToastStore } from "@/stores/toastStore";

// ---------------------------------------------------------------------------
// Mocks -- must be before import of the module under test
// ---------------------------------------------------------------------------

const mockTestBuildDraft = vi.fn().mockResolvedValue({
  tools_tested: 1,
  tools_passed: 1,
  tools_failed: 0,
  tools_skipped: 0,
  credential_issues: [],
  results: [],
  summary: "1 passed",
});

const mockAnswerBuildQuestion = vi.fn().mockResolvedValue(undefined);

const mockPromoteBuildDraft = vi.fn().mockResolvedValue({
  persona: {},
  triggers_created: 2,
  tools_created: 3,
  connectors_needing_setup: [],
  entity_errors: [],
});

const mockUpdatePersona = vi.fn().mockResolvedValue({ id: "persona-1", name: "Test Agent", enabled: true });
const mockBuildUpdateInput = vi.fn((partial: Record<string, unknown>) => ({
  name: partial.name ?? null,
  description: partial.description ?? null,
  system_prompt: null,
  structured_prompt: null,
  icon: null,
  color: null,
  enabled: partial.enabled !== undefined ? partial.enabled : null,
  sensitive: null,
  headless: null,
  max_concurrent: null,
  timeout_ms: null,
  notification_channels: null,
  last_design_result: null,
  model_profile: null,
  max_budget_usd: null,
  max_turns: null,
  design_context: partial.design_context !== undefined ? partial.design_context : null,
  home_team_id: null,
}));

const mockCancelBuildSession = vi.fn().mockResolvedValue(undefined);

vi.mock("@/api/agents/buildSession", () => ({
  testBuildDraft: (...args: unknown[]) => mockTestBuildDraft(...args),
  answerBuildQuestion: (...args: unknown[]) => mockAnswerBuildQuestion(...args),
  promoteBuildDraft: (...args: unknown[]) => mockPromoteBuildDraft(...args),
  cancelBuildSession: (...args: unknown[]) => mockCancelBuildSession(...args),
}));

const mockSetIsCreatingPersona = vi.fn();
const mockSetAgentTab = vi.fn();
vi.mock("@/stores/systemStore", () => {
  const getState = () => ({
    setIsCreatingPersona: mockSetIsCreatingPersona,
    setAgentTab: mockSetAgentTab,
  });
  const useSystemStore = vi.fn(() => ({}));
  useSystemStore.getState = getState;
  return { useSystemStore };
});

// After promote, the receipt is derived from the promoted persona's own
// runtime-verified `setup_status` / `setup_detail`, read back through getPersona.
const mockGetPersona = vi.fn().mockResolvedValue({
  id: "persona-1",
  setup_status: "ready",
  setup_detail: null,
});

vi.mock("@/api/agents/personas", () => ({
  updatePersona: (...args: unknown[]) => mockUpdatePersona(...args),
  buildUpdateInput: (...args: unknown[]) => mockBuildUpdateInput(...args),
  getPersona: (...args: unknown[]) => mockGetPersona(...args),
}));

const mockSendAppNotification = vi.fn().mockResolvedValue(undefined);
vi.mock("@/api/system/system", () => ({
  sendAppNotification: (...args: unknown[]) => mockSendAppNotification(...args),
}));

// `getPersonaManifest` is the manifest SEEDER's only door: promote calls it
// straight after stamping the codex prose so `manifest::ensure` folds that
// prose into `# Mandate` / `# Boundaries` instead of leaving it in the column.
const mockGetPersonaManifest = vi.fn().mockResolvedValue({
  content: "# Mandate\n\nseeded\n",
  lawSections: ["Mandate"],
  selfSections: [],
  pendingProposals: 0,
});
vi.mock("@/api/agents/personaBrain", () => ({
  getPersonaManifest: (...args: unknown[]) => mockGetPersonaManifest(...args),
}));

vi.mock("@/lib/silentCatch", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@/lib/silentCatch")>()),
  silentCatch: () => () => {},
}));

// Mock Tauri event listeners
type ListenerCallback = (event: { payload: Record<string, unknown> }) => void;
const listenerMap = new Map<string, ListenerCallback>();
const mockUnlisten = vi.fn();

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (eventName: string, callback: ListenerCallback) => {
    listenerMap.set(eventName, callback);
    return mockUnlisten;
  }),
}));

// Mock store state
let mockStoreState: Record<string, unknown> = {};
const mockHandleStartTest = vi.fn();
const mockHandleTestComplete = vi.fn();
const mockHandleTestFailed = vi.fn();
const mockHandleRejectTest = vi.fn();
const mockAppendTestOutput = vi.fn();
const mockHandleBuildSessionStatus = vi.fn();
const mockSetToolTestResults = vi.fn();
const mockSetTestSummary = vi.fn();
const mockAppendToolTestResult = vi.fn();
const mockRemoveBuildSession = vi.fn();
const mockDeletePersona = vi.fn().mockResolvedValue(undefined);
const mockSelectPersona = vi.fn();
const mockApplyPersonaOp = vi.fn().mockResolvedValue(undefined);

vi.mock("@/stores/agentStore", () => {
  const getState = () => ({
    ...mockStoreState,
    handleStartTest: mockHandleStartTest,
    handleTestComplete: mockHandleTestComplete,
    handleTestFailed: mockHandleTestFailed,
    handleRejectTest: mockHandleRejectTest,
    appendTestOutput: mockAppendTestOutput,
    handleBuildSessionStatus: mockHandleBuildSessionStatus,
    setToolTestResults: mockSetToolTestResults,
    setTestSummary: mockSetTestSummary,
    appendToolTestResult: mockAppendToolTestResult,
    removeBuildSession: mockRemoveBuildSession,
    deletePersona: mockDeletePersona,
    selectPersona: mockSelectPersona,
    applyPersonaOp: mockApplyPersonaOp,
  });

  const useAgentStore = vi.fn(
    (selector: (s: Record<string, unknown>) => unknown) => {
      return selector(getState() as Record<string, unknown>);
    },
  );
  useAgentStore.getState = getState;

  return { useAgentStore };
});

// ---------------------------------------------------------------------------
// Import under test (AFTER mocks)
// ---------------------------------------------------------------------------

import { useLifecycle, type PromoteResult } from "../useLifecycle";
import type { PersonaCoreLaunchSnapshot } from "@/features/agents/sub_glyph/personaCore/composeCoreProfile";

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

function setStoreState(overrides: Partial<Record<string, unknown>> = {}) {
  mockStoreState = {
    buildPhase: "draft_ready",
    buildTestId: null,
    buildTestPassed: null,
    buildTestOutputLines: [],
    buildTestError: null,
    buildToolTestResults: [],
    buildTestSummary: null,
    buildDraft: null,
    buildSessionId: null,
    buildConnectorLinks: {},
    ...overrides,
  };
}

function simulateEvent(eventName: string, payload: Record<string, unknown>) {
  const callback = listenerMap.get(eventName);
  if (callback) {
    callback({ payload });
  }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

describe("useLifecycle", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    listenerMap.clear();
    setStoreState();
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  // -- handleStartTest ---------------------------------------------------

  describe("handleStartTest", () => {
    it("generates a testId and calls handleStartTest on store", async () => {
      setStoreState({
        buildPhase: "draft_ready",
        buildSessionId: "session-123",
      });

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1" }),
      );

      await act(async () => {
        await result.current.handleStartTest();
      });

      expect(mockHandleStartTest).toHaveBeenCalledWith(
        expect.stringMatching(/^test_\d+$/),
      );
    });

    it("calls testBuildDraft with sessionId and personaId", async () => {
      setStoreState({
        buildPhase: "draft_ready",
        buildSessionId: "session-123",
      });

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1" }),
      );

      await act(async () => {
        await result.current.handleStartTest();
      });

      expect(mockTestBuildDraft).toHaveBeenCalledWith("session-123", "persona-1");
    });

    it("calls handleTestComplete with true when all tools pass", async () => {
      setStoreState({
        buildPhase: "draft_ready",
        buildSessionId: "session-123",
      });

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1" }),
      );

      await act(async () => {
        await result.current.handleStartTest();
      });

      expect(mockHandleTestComplete).toHaveBeenCalledWith(true, "1 passed");
    });

    it("only starts when buildPhase is draft_ready or test_complete", async () => {
      setStoreState({ buildPhase: "testing", buildSessionId: "session-123" });

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1" }),
      );

      await act(async () => {
        await result.current.handleStartTest();
      });

      expect(mockHandleStartTest).not.toHaveBeenCalled();
      expect(mockTestBuildDraft).not.toHaveBeenCalled();
    });

    it("calls handleTestFailed on API error", async () => {
      mockTestBuildDraft.mockRejectedValueOnce(new Error("Network error"));
      setStoreState({
        buildPhase: "draft_ready",
        buildSessionId: "session-123",
      });

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1" }),
      );

      await act(async () => {
        await result.current.handleStartTest();
      });

      expect(mockHandleTestFailed).toHaveBeenCalledWith("Network error");
    });

    it("carries the backend's reason when IPC rejects with an AppError object", async () => {
      mockTestBuildDraft.mockRejectedValueOnce({
        error: "Build session sess-9 is in phase resolving",
        kind: "validation",
      });
      setStoreState({ buildPhase: "draft_ready", buildSessionId: "session-123" });

      const { result } = renderHook(() => useLifecycle({ personaId: "persona-1" }));
      await act(async () => { await result.current.handleStartTest(); });

      expect(mockHandleTestFailed).toHaveBeenCalledWith("Build session sess-9 is in phase resolving");
    });

    it("reports failures correctly in summary", async () => {
      mockTestBuildDraft.mockResolvedValueOnce({
        tools_tested: 3,
        tools_passed: 2,
        tools_failed: 1,
        tools_skipped: 0,
        credential_issues: [],
        results: [],
      });

      setStoreState({
        buildPhase: "draft_ready",
        buildSessionId: "session-123",
      });

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1" }),
      );

      await act(async () => {
        await result.current.handleStartTest();
      });

      expect(mockHandleTestComplete).toHaveBeenCalledWith(
        false,
        expect.stringContaining("failed"),
      );
    });

    // The backend's promote gate HOLDS on `tools_unverified > 0` — a tool the
    // build model listed but never actually called. If the UI still rendered
    // that as "all passed / ready to promote", the two decision centres would
    // disagree and the green Approve button would lie about a held build.
    it("does not read as passed when tools were counted but never called", async () => {
      mockTestBuildDraft.mockResolvedValueOnce({
        tools_tested: 1,
        tools_passed: 1,
        tools_failed: 0,
        tools_skipped: 0,
        tools_unverified: 1,
        unverified_reasons: [
          { tool_name: "web_search", connector: null, reason: "marked CLI-native; no call made" },
        ],
        credential_issues: [],
        results: [
          { tool_name: "gmail", status: "passed" },
          { tool_name: "web_search", status: "unverified" },
        ],
      });

      setStoreState({ buildPhase: "draft_ready", buildSessionId: "session-123" });

      const { result } = renderHook(() => useLifecycle({ personaId: "persona-1" }));
      await act(async () => {
        await result.current.handleStartTest();
      });

      expect(mockHandleTestComplete).toHaveBeenCalledWith(
        false,
        expect.stringContaining("unverified"),
      );
    });

    it("still reads as passed when nothing is unverified", async () => {
      mockTestBuildDraft.mockResolvedValueOnce({
        tools_tested: 2,
        tools_passed: 2,
        tools_failed: 0,
        tools_skipped: 1,
        tools_unverified: 0,
        credential_issues: [],
        results: [],
      });

      setStoreState({ buildPhase: "draft_ready", buildSessionId: "session-123" });

      const { result } = renderHook(() => useLifecycle({ personaId: "persona-1" }));
      await act(async () => {
        await result.current.handleStartTest();
      });

      expect(mockHandleTestComplete).toHaveBeenCalledWith(true, "2 passed, 1 skipped");
    });
  });

  // -- Event listeners ---------------------------------------------------

  describe("build-test-tool-result listener", () => {
    it("registers a listener for build-test-tool-result events", async () => {
      setStoreState({
        buildPhase: "testing",
        buildSessionId: "session-123",
      });

      renderHook(() => useLifecycle({ personaId: "persona-1" }));

      await act(async () => {});

      expect(listenerMap.has("build-test-tool-result")).toBe(true);
    });

    it("detaches a listener that resolves after the hook unmounted", async () => {
      const { listen } = await import("@tauri-apps/api/event");
      let resolveListen!: (un: () => void) => void;
      vi.mocked(listen).mockImplementationOnce(
        () => new Promise<() => void>((r) => { resolveListen = r; }),
      );
      const lateUnlisten = vi.fn();

      const { unmount } = renderHook(() => useLifecycle({ personaId: "persona-1" }));
      unmount();
      await act(async () => { resolveListen(lateUnlisten); });

      expect(lateUnlisten).toHaveBeenCalledTimes(1);
    });

    it("filters events by session_id", async () => {
      setStoreState({
        buildPhase: "testing",
        buildSessionId: "session-123",
      });

      renderHook(() => useLifecycle({ personaId: "persona-1" }));

      await act(async () => {});

      // Simulate event with wrong session_id
      simulateEvent("build-test-tool-result", {
        session_id: "other-session",
        tool_name: "slack",
        status: "passed",
        tested: 1,
        total: 1,
      });

      expect(mockAppendToolTestResult).not.toHaveBeenCalled();
    });

    it("appends tool test result on matching session_id", async () => {
      setStoreState({
        buildPhase: "testing",
        buildSessionId: "session-123",
      });

      renderHook(() => useLifecycle({ personaId: "persona-1" }));

      await act(async () => {});

      simulateEvent("build-test-tool-result", {
        session_id: "session-123",
        tool_name: "slack",
        status: "passed",
        http_status: 200,
        latency_ms: 150,
        tested: 1,
        total: 1,
      });

      expect(mockAppendToolTestResult).toHaveBeenCalledWith(
        expect.objectContaining({
          tool_name: "slack",
          status: "passed",
        }),
      );
      expect(mockAppendTestOutput).toHaveBeenCalled();
    });
  });

  // -- handleRefine ------------------------------------------------------

  describe("handleRefine", () => {
    it("calls answerBuildQuestion with _refine cellKey", async () => {
      setStoreState({
        buildPhase: "draft_ready",
        buildSessionId: "session-123",
      });

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1" }),
      );

      await act(async () => {
        await result.current.handleRefine("Please update the Slack integration");
      });

      expect(mockAnswerBuildQuestion).toHaveBeenCalledWith(
        "session-123",
        "_refine",
        "Please update the Slack integration",
      );
    });

    it("resets test state by calling handleRejectTest before refining", async () => {
      setStoreState({
        buildPhase: "draft_ready",
        buildSessionId: "session-123",
      });

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1" }),
      );

      await act(async () => {
        await result.current.handleRefine("Fix the tools");
      });

      expect(mockHandleRejectTest).toHaveBeenCalled();
    });

    it("a failed refine toasts an error and reports false so the composer can keep the text", async () => {
      setStoreState({
        buildPhase: "draft_ready",
        buildSessionId: "session-123",
      });
      mockAnswerBuildQuestion.mockRejectedValueOnce({ error: "session gone", kind: "NotFound" });
      useToastStore.setState({ toasts: [] });

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1" }),
      );

      let outcome: unknown;
      await act(async () => {
        outcome = await result.current.handleRefine("keep this text");
      });

      expect(outcome).toBe(false);
      expect(useToastStore.getState().toasts.some((x) => x.type === "error")).toBe(true);
    });

    it("only callable when buildPhase is draft_ready or test_complete", async () => {
      setStoreState({
        buildPhase: "testing",
        buildSessionId: "session-123",
      });

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1" }),
      );

      await act(async () => {
        await result.current.handleRefine("some feedback");
      });

      expect(mockAnswerBuildQuestion).not.toHaveBeenCalled();
    });
  });

  // -- handlePromote ----------------------------------------------------

  describe("handlePromote", () => {
    it("calls promoteBuildDraft when draft has rich agent_ir", async () => {
      const draftIR = { system_prompt: "You are a bot", tools: ["slack"], triggers: [] };
      setStoreState({
        buildPhase: "test_complete",
        buildTestPassed: true,
        buildDraft: draftIR,
        buildSessionId: "session-123",
      });

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1" }),
      );

      await act(async () => {
        await result.current.handlePromote();
      });

      expect(mockPromoteBuildDraft).toHaveBeenCalledWith("session-123", "persona-1", undefined);
    });

    it("uses Rust promote path when session exists even without rich draft fields", async () => {
      const draftIR = { name: "Bot", description: "Desc" };
      setStoreState({
        buildPhase: "test_complete",
        buildTestPassed: true,
        buildDraft: draftIR,
        buildSessionId: "session-123",
      });

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1" }),
      );

      await act(async () => {
        await result.current.handlePromote();
      });

      expect(mockPromoteBuildDraft).toHaveBeenCalledWith("session-123", "persona-1", undefined);
    });

    it("transitions to promoted phase on success", async () => {
      const draftIR = { system_prompt: "You are a bot", tools: [] };
      setStoreState({
        buildPhase: "test_complete",
        buildTestPassed: true,
        buildDraft: draftIR,
        buildSessionId: "session-123",
      });

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1" }),
      );

      await act(async () => {
        await result.current.handlePromote();
      });

      expect(mockHandleBuildSessionStatus).toHaveBeenCalledWith(
        expect.objectContaining({
          type: "session_status",
          phase: "promoted",
        }),
      );
    });

    it("returns PromoteResult with entity counts on success", async () => {
      const draftIR = { system_prompt: "You are a bot", tools: [] };
      setStoreState({
        buildPhase: "test_complete",
        buildTestPassed: true,
        buildDraft: draftIR,
        buildSessionId: "session-123",
      });

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1" }),
      );

      let promoteResult: { success: boolean; triggersCreated: number; toolsCreated: number } | undefined;
      await act(async () => {
        promoteResult = await result.current.handlePromote();
      });

      expect(promoteResult!.success).toBe(true);
      expect(promoteResult!.triggersCreated).toBe(2);
      expect(promoteResult!.toolsCreated).toBe(3);
    });

    it("guards against non-test_complete phase", async () => {
      setStoreState({
        buildPhase: "draft_ready",
        buildTestPassed: true,
        buildDraft: { name: "Bot" },
        buildSessionId: "session-123",
      });

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1" }),
      );

      let promoteResult: { success: boolean } | undefined;
      await act(async () => {
        promoteResult = await result.current.handlePromote();
      });

      expect(promoteResult!.success).toBe(false);
      expect(mockUpdatePersona).not.toHaveBeenCalled();
      expect(mockPromoteBuildDraft).not.toHaveBeenCalled();
    });

    it("guards against buildTestPassed not being true", async () => {
      setStoreState({
        buildPhase: "test_complete",
        buildTestPassed: false,
        buildDraft: { name: "Bot" },
        buildSessionId: "session-123",
      });

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1" }),
      );

      let promoteResult: { success: boolean } | undefined;
      await act(async () => {
        promoteResult = await result.current.handlePromote();
      });

      expect(promoteResult!.success).toBe(false);
      expect(mockUpdatePersona).not.toHaveBeenCalled();
      expect(mockPromoteBuildDraft).not.toHaveBeenCalled();
    });
  });

  // -- handlePromote: readiness receipt -----------------------------------
  // Every promote outcome hands back a receipt the surface can act on. The
  // needs-setup verdict comes from the promoted persona's runtime-verified
  // setup_detail, never from the promote JSON's connectors_needing_setup.

  describe("handlePromote receipt", () => {
    function promotableState() {
      setStoreState({
        buildPhase: "test_complete",
        buildTestPassed: true,
        buildDraft: { system_prompt: "You are a bot", tools: [] },
        buildSessionId: "session-123",
      });
    }

    function setupDetail(blockers: Array<{ connector: string; kind: string; detail: string }>) {
      return JSON.stringify({
        blockers,
        has_autonomous_trigger: false,
        triggers: [],
        preview: "",
        notes: [],
      });
    }

    it("case 1: a refused promote resolves a failed receipt carrying the backend's reason", async () => {
      promotableState();
      mockPromoteBuildDraft.mockRejectedValueOnce({
        error: "Build session agent_ir parse error: x",
        kind: "Validation",
      });

      const { result } = renderHook(() => useLifecycle({ personaId: "persona-1" }));

      let promoteResult: PromoteResult | undefined;
      await act(async () => {
        promoteResult = await result.current.handlePromote();
      });

      expect(promoteResult!.success).toBe(false);
      expect(promoteResult!.receipt).toEqual({
        kind: "failed",
        message: "Build session agent_ir parse error: x",
      });
      expect(mockHandleBuildSessionStatus).not.toHaveBeenCalled();
    });

    it("case 2: needs_setup lists the runtime-verified blockers, not the promote JSON's pre-filter", async () => {
      promotableState();
      mockPromoteBuildDraft.mockResolvedValueOnce({
        persona: { id: "persona-1" },
        triggers_created: 0,
        tools_created: 1,
        connectors_needing_setup: ["gmail", "slack"],
      });
      mockGetPersona.mockResolvedValueOnce({
        id: "persona-1",
        setup_status: "needs_credentials",
        setup_detail: setupDetail([{ connector: "slack", kind: "vault_credential", detail: "slack" }]),
      });

      const { result } = renderHook(() => useLifecycle({ personaId: "persona-1" }));

      let promoteResult: PromoteResult | undefined;
      await act(async () => {
        promoteResult = await result.current.handlePromote();
      });

      expect(mockGetPersona).toHaveBeenCalledWith("persona-1");
      expect(promoteResult!.receipt).toMatchObject({ kind: "needs_setup", connectors: ["slack"] });
    });

    it("case 5: connectors the promote JSON flagged but the resolver verified ready do not hold the persona", async () => {
      promotableState();
      mockPromoteBuildDraft.mockResolvedValueOnce({
        persona: { id: "persona-1" },
        triggers_created: 0,
        tools_created: 1,
        connectors_needing_setup: ["gmail"],
      });
      mockGetPersona.mockResolvedValueOnce({
        id: "persona-1",
        setup_status: "ready",
        setup_detail: setupDetail([]),
      });

      const { result } = renderHook(() => useLifecycle({ personaId: "persona-1" }));

      let promoteResult: PromoteResult | undefined;
      await act(async () => {
        promoteResult = await result.current.handlePromote();
      });

      expect(promoteResult!.receipt).toEqual({ kind: "ready" });
      expect(mockSendAppNotification).toHaveBeenCalledWith("Agent Promoted", expect.any(String));
    });

    it("case 4: a second promote in the same tick does not reach IPC and reads in_flight", async () => {
      promotableState();

      const { result } = renderHook(() => useLifecycle({ personaId: "persona-1" }));

      let first: PromoteResult | undefined;
      let second: PromoteResult | undefined;
      await act(async () => {
        const a = result.current.handlePromote();
        const b = result.current.handlePromote();
        [first, second] = await Promise.all([a, b]);
      });

      expect(mockPromoteBuildDraft).toHaveBeenCalledTimes(1);
      expect(second!.receipt).toEqual({ kind: "in_flight" });
      expect(first!.receipt).toEqual({ kind: "ready" });
    });

    it("[guard] a clean promote keeps the 'Agent Promoted' notification", async () => {
      promotableState();

      const { result } = renderHook(() => useLifecycle({ personaId: "persona-1" }));

      await act(async () => {
        await result.current.handlePromote();
      });

      expect(mockSendAppNotification).toHaveBeenCalledWith("Agent Promoted", expect.any(String));
    });
  });

  // -- handlePromote: codex core snapshot (seam b) -----------------------
  // The build layout (Sheet · Cinema) captures the Persona Core Codex state at Launch;
  // handlePromote consumes it once AFTER promoteBuildDraft resolves (i.e. after
  // the Rust seed-if-absent stamp ran inside the command) and writes the
  // composed MANIFEST SEED PROSE through updatePersona({ core_profile }), then
  // opens the manifest so the seeder folds that prose into the law sections.

  describe("handlePromote codex core snapshot", () => {
    const codexSnapshot = (): PersonaCoreLaunchSnapshot => ({
      state: {
        archetypeId: "guardian",
        conflictStyle: "analyst",
        traits: [],
        model: "sonnet",
        effort: "medium",
      },
      archetype: {
        id: "guardian",
        name: "Guardian",
        tagline: "Nothing ships unverified",
        icon: "ShieldCheck",
        color: "teal",
        recipeAffinity: [],
        persona: {
          core: {
            motivation: "Hold the line.",
            stance: "Nothing ships unverified.",
            northStarCommitment: "The product just works.",
            riskTolerance: 0.15,
            speedVsQuality: 0.2,
            conflictStyle: "challenger",
            deference: 0.25,
          },
        },
      },
    });

    function promotableState() {
      setStoreState({
        buildPhase: "test_complete",
        buildTestPassed: true,
        buildDraft: { system_prompt: "You are a bot", tools: [] },
        buildSessionId: "session-123",
      });
    }

    it("writes the composed manifest seed prose through updatePersona after promote", async () => {
      promotableState();
      const consume = vi.fn().mockReturnValue(codexSnapshot());

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1", consumeCoreSnapshot: consume }),
      );

      await act(async () => {
        await result.current.handlePromote();
      });

      expect(consume).toHaveBeenCalledTimes(1);
      expect(mockUpdatePersona).toHaveBeenCalledTimes(1);
      expect(mockUpdatePersona).toHaveBeenCalledWith("persona-1", expect.anything());
      const partial = mockBuildUpdateInput.mock.calls[0]![0] as { core_profile?: string };
      const core = JSON.parse(partial.core_profile!) as Record<string, unknown>;
      // The archetype's authored PROSE survives.
      expect(core.motivation).toBe("Hold the line.");
      expect(core.stance).toBe("Nothing ships unverified.");
      // No dial is ever written: the prompt stopped rendering them in Stage B,
      // and the Rust law seeder reads prose keys only.
      for (const dial of ["riskTolerance", "speedVsQuality", "deference", "conflictStyle"]) {
        expect(dial in core).toBe(false);
      }
      // The seeder door is opened straight after the stamp, for this persona.
      expect(mockGetPersonaManifest).toHaveBeenCalledWith("persona-1");
      // Ordering: the explicit update lands strictly AFTER the promote (whose
      // Rust body already ran the seed-if-absent stamp before returning).
      expect(mockPromoteBuildDraft.mock.invocationCallOrder[0]!).toBeLessThan(
        mockUpdatePersona.mock.invocationCallOrder[0]!,
      );
    });

    it("does nothing when no snapshot was captured", async () => {
      promotableState();
      const consume = vi.fn().mockReturnValue(null);

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1", consumeCoreSnapshot: consume }),
      );

      await act(async () => {
        await result.current.handlePromote();
      });

      expect(consume).toHaveBeenCalledTimes(1);
      expect(mockUpdatePersona).not.toHaveBeenCalled();
    });

    it("does nothing when the codex was untouched (composer returns null)", async () => {
      promotableState();
      const consume = vi.fn().mockReturnValue({
        state: {
          archetypeId: null,
          conflictStyle: null,
          traits: [],
          model: "opus",
          effort: "xhigh",
        },
        archetype: null,
      } satisfies PersonaCoreLaunchSnapshot);

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1", consumeCoreSnapshot: consume }),
      );

      await act(async () => {
        await result.current.handlePromote();
      });

      expect(mockUpdatePersona).not.toHaveBeenCalled();
    });

    it("writes a configured model tier and effort to model_profile, over the build's profile", async () => {
      promotableState();
      mockGetPersona.mockResolvedValueOnce({
        id: "persona-1",
        setup_status: "ready",
        setup_detail: null,
        model_profile: '{"model":"claude-sonnet-5-5","prompt_cache_policy":"long"}',
      });
      const consume = vi.fn().mockReturnValue({
        state: { archetypeId: null, conflictStyle: null, traits: [], model: "opus", effort: "high" },
        archetype: null,
      } satisfies PersonaCoreLaunchSnapshot);

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1", consumeCoreSnapshot: consume }),
      );
      await act(async () => {
        await result.current.handlePromote();
      });

      expect(mockApplyPersonaOp).toHaveBeenCalledTimes(1);
      const [pid, op] = mockApplyPersonaOp.mock.calls[0]! as [string, { kind: string; model_profile: string }];
      expect(pid).toBe("persona-1");
      expect(op.kind).toBe("SwitchModel");
      expect(JSON.parse(op.model_profile)).toEqual({
        model: "opus",
        provider: "anthropic",
        effort: "high",
        prompt_cache_policy: "long",
      });
      // The write lands after promote, so the build's solo-use-case seed cannot overwrite it.
      expect(mockPromoteBuildDraft.mock.invocationCallOrder[0]!).toBeLessThan(
        mockApplyPersonaOp.mock.invocationCallOrder[0]!,
      );
    });

    it("an untouched core leaves model_profile to the build", async () => {
      promotableState();
      const consume = vi.fn().mockReturnValue({
        state: { archetypeId: null, conflictStyle: null, traits: [], model: "sonnet", effort: "medium" },
        archetype: null,
      } satisfies PersonaCoreLaunchSnapshot);

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1", consumeCoreSnapshot: consume }),
      );
      await act(async () => {
        await result.current.handlePromote();
      });

      expect(mockApplyPersonaOp).not.toHaveBeenCalled();
    });

    it("composes over the design payload's own core when no archetype was picked", async () => {
      setStoreState({
        buildPhase: "test_complete",
        buildTestPassed: true,
        buildDraft: {
          system_prompt: "You are a bot",
          persona: {
            core: {
              motivation: "LLM motivation.",
              stance: "LLM stance.",
              northStarCommitment: "LLM commitment.",
              riskTolerance: 0.3,
              speedVsQuality: 0.7,
              conflictStyle: "pragmatist",
              deference: 0.6,
            },
          },
        },
        buildSessionId: "session-123",
      });
      // A trait is what makes an archetype-less codex compose at all now: the
      // conflict style is carried as a build-intent directive, not a manifest
      // field, so on its own it authors nothing.
      const consume = vi.fn().mockReturnValue({
        state: {
          archetypeId: null,
          conflictStyle: "challenger",
          traits: ["terse"],
          model: "sonnet",
          effort: "medium",
        },
        archetype: null,
      } satisfies PersonaCoreLaunchSnapshot);

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1", consumeCoreSnapshot: consume }),
      );

      await act(async () => {
        await result.current.handlePromote();
      });

      const partial = mockBuildUpdateInput.mock.calls[0]![0] as { core_profile?: string };
      const core = JSON.parse(partial.core_profile!) as Record<string, unknown>;
      expect(core.motivation).toBe("LLM motivation.");
      expect(core.stance).toBe("LLM stance.");
      expect("riskTolerance" in core).toBe(false);
      expect("conflictStyle" in core).toBe(false);
    });

    it("stays non-fatal: a failed core update does not fail the promote", async () => {
      promotableState();
      mockUpdatePersona.mockRejectedValueOnce(new Error("offline"));
      const consume = vi.fn().mockReturnValue(codexSnapshot());

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1", consumeCoreSnapshot: consume }),
      );

      let promoteResult: { success: boolean } | undefined;
      await act(async () => {
        promoteResult = await result.current.handlePromote();
      });

      expect(promoteResult!.success).toBe(true);
    });
  });

  // -- handleRejectTest --------------------------------------------------

  describe("handleRejectTest", () => {
    it("cancels the session, removes it, deletes the draft persona, and routes home", async () => {
      setStoreState({
        buildPhase: "test_complete",
        buildSessionId: "session-123",
        buildPersonaId: "persona-1",
      });

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1" }),
      );

      await act(async () => {
        await result.current.handleRejectTest();
      });

      expect(mockCancelBuildSession).toHaveBeenCalledWith("session-123");
      expect(mockRemoveBuildSession).toHaveBeenCalledWith("session-123");
      expect(mockDeletePersona).toHaveBeenCalledWith("persona-1");
      expect(mockSetIsCreatingPersona).toHaveBeenCalledWith(false);
      expect(mockSetAgentTab).toHaveBeenCalledWith("all");
      expect(mockSelectPersona).toHaveBeenCalledWith(null);
    });
  });

  // -- Returned state ----------------------------------------------------

  describe("returned state", () => {
    it("exposes isTesting derived from buildPhase", () => {
      setStoreState({ buildPhase: "testing" });

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1" }),
      );

      expect(result.current.isTesting).toBe(true);
    });

    it("exposes isTestComplete derived from buildPhase", () => {
      setStoreState({ buildPhase: "test_complete" });

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1" }),
      );

      expect(result.current.isTestComplete).toBe(true);
    });

    it("exposes buildTestPassed from store", () => {
      setStoreState({ buildTestPassed: true });

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1" }),
      );

      expect(result.current.buildTestPassed).toBe(true);
    });

    it("exposes buildTestError from store", () => {
      setStoreState({ buildTestError: "Something failed" });

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1" }),
      );

      expect(result.current.buildTestError).toBe("Something failed");
    });

    it("exposes buildTestOutputLines from store", () => {
      setStoreState({
        buildTestOutputLines: ["line 1", "line 2"],
      });

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1" }),
      );

      expect(result.current.buildTestOutputLines).toEqual([
        "line 1",
        "line 2",
      ]);
    });

    it("exposes buildToolTestResults from store", () => {
      const results = [{ tool_name: "slack", status: "passed" }];
      setStoreState({ buildToolTestResults: results });

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1" }),
      );

      expect(result.current.buildToolTestResults).toEqual(results);
    });

    it("exposes buildTestSummary from store", () => {
      setStoreState({ buildTestSummary: "3 passed, 0 failed" });

      const { result } = renderHook(() =>
        useLifecycle({ personaId: "persona-1" }),
      );

      expect(result.current.buildTestSummary).toBe("3 passed, 0 failed");
    });
  });
});
