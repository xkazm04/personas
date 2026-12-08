import { describe, it, expect, beforeEach, vi } from "vitest";
// The event-driven state machine is the unit under test, so the test has to
// capture the handlers `listen()` is given. The tauriMock helpers only cover
// `invoke`; `listen` is mocked globally in `src/test/setup.ts`.
import { listen } from "@tauri-apps/api/event";
import { renderHook, act, waitFor } from "@testing-library/react";
import { useAutoInstaller, MAX_INSTALL_OUTPUT_LINES, toInstallPhase } from "../useAutoInstaller";
import { EventName } from "@/lib/eventRegistry";
import { mockedTauriInvoke, resetInvokeMocks } from "@/test/tauriMock";

// Set IPC token so invokeWithTimeout doesn't enter the token-wait loop.
(globalThis as Record<string, unknown>).__IPC_TOKEN = "test-token";

const mockedListen = vi.mocked(listen);

type Handler = (event: { payload: unknown }) => void;

/**
 * Install a `listen` mock that records each event's handler and its unlisten,
 * so the test can drive the backend's event stream by hand.
 */
function captureListeners() {
  const handlers = new Map<string, Handler>();
  const unlistens: ReturnType<typeof vi.fn>[] = [];
  mockedListen.mockImplementation(async (event: string, handler: Handler) => {
    handlers.set(event, handler);
    const unlisten = vi.fn();
    unlistens.push(unlisten);
    return unlisten;
  });
  return {
    handlers,
    unlistens,
    emit(event: string, payload: unknown) {
      const h = handlers.get(event);
      if (!h) throw new Error(`no handler registered for ${event}`);
      act(() => { h({ payload }); });
    },
  };
}

describe("useAutoInstaller", () => {
  beforeEach(() => {
    resetInvokeMocks();
    mockedListen.mockReset();
  });

  it("starts idle", () => {
    captureListeners();
    const { result } = renderHook(() => useAutoInstaller());
    expect(result.current.nodeState).toEqual({
      phase: "idle", progressPct: 0, outputLines: [], error: null, manualCommand: null,
    });
    expect(result.current.claudeState.phase).toBe("idle");
  });

  it("drives one target through downloading -> installing -> completed", async () => {
    const bus = captureListeners();
    const { result } = renderHook(() => useAutoInstaller());

    await act(async () => { await result.current.install("node"); });
    expect(result.current.nodeState.phase).toBe("downloading");
    // The sibling target must not be dragged along.
    expect(result.current.claudeState.phase).toBe("idle");

    bus.emit(EventName.SETUP_STATUS, {
      install_id: "i-1", target: "node", status: "installing",
      progress_pct: 40, error: null, manual_command: null,
    });
    expect(result.current.nodeState.phase).toBe("installing");
    expect(result.current.nodeState.progressPct).toBe(40);

    bus.emit(EventName.SETUP_STATUS, {
      install_id: "i-1", target: "node", status: "completed",
      progress_pct: 100, error: null, manual_command: null,
    });
    expect(result.current.nodeState.phase).toBe("completed");
  });

  it("appends output lines in arrival order, per target", async () => {
    const bus = captureListeners();
    const { result } = renderHook(() => useAutoInstaller());
    await act(async () => { await result.current.install("all"); });

    bus.emit(EventName.SETUP_OUTPUT, { install_id: "i", target: "node", line: "one" });
    bus.emit(EventName.SETUP_OUTPUT, { install_id: "i", target: "claude_cli", line: "other" });
    bus.emit(EventName.SETUP_OUTPUT, { install_id: "i", target: "node", line: "two" });

    expect(result.current.nodeState.outputLines).toEqual(["one", "two"]);
    expect(result.current.claudeState.outputLines).toEqual(["other"]);
  });

  it("parses the backend's status at the boundary: 'cancelled' is its own phase, unknown is idle", () => {
    expect(toInstallPhase("cancelled")).toBe("cancelled");
    expect(toInstallPhase("installing")).toBe("installing");
    expect(toInstallPhase("something-new")).toBe("idle");
  });

  it("carries a backend 'cancelled' status into the cancelled phase", async () => {
    const bus = captureListeners();
    const { result } = renderHook(() => useAutoInstaller());
    await act(async () => { await result.current.install("claude_cli"); });

    bus.emit(EventName.SETUP_STATUS, {
      install_id: "i", target: "claude_cli", status: "cancelled",
      progress_pct: null, error: null, manual_command: null,
    });
    expect(result.current.claudeState.phase).toBe("cancelled");
    // A null progress must not clobber the value already shown.
    expect(result.current.claudeState.progressPct).toBe(0);
  });

  it("carries error and manual command through a failed status", async () => {
    const bus = captureListeners();
    const { result } = renderHook(() => useAutoInstaller());
    await act(async () => { await result.current.install("node"); });

    bus.emit(EventName.SETUP_STATUS, {
      install_id: "i", target: "node", status: "failed",
      progress_pct: null, error: "boom", manual_command: "npm i -g node",
    });
    expect(result.current.nodeState).toMatchObject({
      phase: "failed", error: "boom", manualCommand: "npm i -g node",
    });
  });

  it("cancel unsubscribes and marks every in-flight target cancelled", async () => {
    const bus = captureListeners();
    const { result } = renderHook(() => useAutoInstaller());
    await act(async () => { await result.current.install("all"); });
    expect(bus.unlistens).toHaveLength(2);

    act(() => { result.current.cancel(); });

    await waitFor(() => {
      for (const u of bus.unlistens) expect(u).toHaveBeenCalled();
    });
    // Said, not silently idle - and no longer an in-flight phase.
    expect(result.current.nodeState.phase).toBe("cancelled");
    expect(result.current.claudeState.phase).toBe("cancelled");
    expect(result.current.nodeState.progressPct).toBe(0);
  });

  it("cancel leaves a target that was not installing as it was", async () => {
    captureListeners();
    const { result } = renderHook(() => useAutoInstaller());
    await act(async () => { await result.current.install("node"); });
    act(() => { result.current.cancel(); });
    expect(result.current.nodeState.phase).toBe("cancelled");
    expect(result.current.claudeState.phase).toBe("idle");
  });

  it("a second install tears down the first run's listeners", async () => {
    const bus = captureListeners();
    const { result } = renderHook(() => useAutoInstaller());

    await act(async () => { await result.current.install("node"); });
    const firstRun = [...bus.unlistens];
    await act(async () => { await result.current.install("node"); });

    for (const u of firstRun) expect(u).toHaveBeenCalled();
    expect(bus.unlistens).toHaveLength(4);
  });

  it("caps the retained transcript at MAX_INSTALL_OUTPUT_LINES, keeping the tail", async () => {
    const bus = captureListeners();
    const { result } = renderHook(() => useAutoInstaller());
    await act(async () => { await result.current.install("node"); });

    const total = MAX_INSTALL_OUTPUT_LINES + 25;
    for (let i = 0; i < total; i++) {
      bus.emit(EventName.SETUP_OUTPUT, { install_id: "i", target: "node", line: `line ${i}` });
    }

    const lines = result.current.nodeState.outputLines;
    expect(lines).toHaveLength(MAX_INSTALL_OUTPUT_LINES);
    // The newest line survives; the oldest 25 are dropped.
    expect(lines[lines.length - 1]).toBe(`line ${total - 1}`);
    expect(lines[0]).toBe(`line ${total - MAX_INSTALL_OUTPUT_LINES}`);
  });

  it("a second install started mid-registration does not leak or double-append", async () => {
    const handlers = new Map<string, Handler[]>();
    const unlistens: ReturnType<typeof vi.fn>[] = [];
    // Hold the FIRST listen() open so the second install() starts inside the
    // first's registration window — the exact race the runId token closes.
    let releaseFirst: () => void = () => {};
    let listenCalls = 0;
    mockedListen.mockImplementation(async (event: string, handler: Handler) => {
      listenCalls += 1;
      if (listenCalls === 1) {
        await new Promise<void>((resolve) => { releaseFirst = resolve; });
      }
      const list = handlers.get(event) ?? [];
      list.push(handler);
      handlers.set(event, list);
      const unlisten = vi.fn();
      unlistens.push(unlisten);
      return unlisten;
    });

    const { result } = renderHook(() => useAutoInstaller());

    let firstInstall: Promise<void> | undefined;
    await act(async () => {
      firstInstall = result.current.install("node");
      await result.current.install("node");   // second run wins
      releaseFirst();
      await firstInstall;
    });

    // The winning run registered first (the loser's listen was held open), so
    // the LAST unlisten belongs to the superseded run — and it was released.
    expect(unlistens).toHaveLength(3);
    expect(unlistens[2]).toHaveBeenCalled();
    expect(unlistens[0]).not.toHaveBeenCalled();
    expect(unlistens[1]).not.toHaveBeenCalled();
    const outputHandlers = handlers.get(EventName.SETUP_OUTPUT) ?? [];
    act(() => {
      for (const h of outputHandlers) h({ payload: { install_id: "i", target: "node", line: "solo" } });
    });
    // One line, not one per surviving handler.
    expect(result.current.nodeState.outputLines).toEqual(["solo"]);
  });

  it("a rejected start keeps the backend's AppError message", async () => {
    captureListeners();
    // invokeWithTimeout rejects with the AppError OBJECT, not an Error, so the
    // old `instanceof Error` ladder replaced every refusal with one English
    // literal and InstallButton's translated fallback never got a say.
    mockedTauriInvoke.mockRejectedValue({ error: "Another install is already running", kind: "Validation" });
    const { result } = renderHook(() => useAutoInstaller());
    await act(async () => { await result.current.install("node"); });
    expect(result.current.nodeState.phase).toBe("failed");
    expect(result.current.nodeState.error).toBe("Another install is already running");
  });

  it("unsubscribes on unmount", async () => {
    const bus = captureListeners();
    const { result, unmount } = renderHook(() => useAutoInstaller());
    await act(async () => { await result.current.install("node"); });

    unmount();
    for (const u of bus.unlistens) expect(u).toHaveBeenCalled();
  });
});
