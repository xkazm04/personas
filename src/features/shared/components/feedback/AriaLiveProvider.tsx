import { createContext, useCallback, useContext, useEffect, useRef, useState, type ReactNode } from 'react';

// ---------------------------------------------------------------------------
// Context
// ---------------------------------------------------------------------------

type Politeness = 'polite' | 'assertive';

interface AriaLiveContextValue {
  announce: (message: string, politeness?: Politeness) => void;
}

const AriaLiveContext = createContext<AriaLiveContextValue | null>(null);

/** Time between two queued announcements (drain to drain). */
const ANNOUNCE_SPACING_MS = 150;
/** Time the region sits empty before the next text is set (inside the spacing). */
const ANNOUNCE_CLEAR_GAP_MS = 50;

// ---------------------------------------------------------------------------
// Provider
// ---------------------------------------------------------------------------

/**
 * Renders two screen-reader-only live regions (polite + assertive) at the app
 * root.  Components call `useAnnounce()` to push status messages without
 * requiring focus changes, satisfying WCAG 2.1 SC 4.1.3.
 */
export function AriaLiveProvider({ children }: { children: ReactNode }) {
  const [politeMessage, setPoliteMessage] = useState('');
  const [assertiveMessage, setAssertiveMessage] = useState('');

  // The two region nodes stay mounted for the provider's life and only their
  // text changes. Screen readers voice a CHANGE inside an existing live region;
  // the previous version re-keyed the region per message, so each message
  // arrived as a freshly inserted node already holding its text, which is
  // commonly not voiced. A repeated identical message is still re-voiced: each
  // drain first clears the region and sets the text in a later commit, so the
  // same string produces two distinct text mutations (empty, then the text).
  //
  // A burst of announce() calls in one tick would otherwise collapse: React
  // coalesces the setState calls so only the LAST message reaches the live
  // region — intermediate messages are dropped and never spoken. Queue messages
  // and flush one per interval so each gets its own commits, i.e. its own
  // screen-reader utterance.
  const queueRef = useRef<Array<{ message: string; politeness: Politeness }>>([]);
  const timerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  const drain = useCallback(() => {
    const next = queueRef.current.shift();
    if (!next) {
      timerRef.current = null;
      return;
    }
    const setMessage = next.politeness === 'assertive' ? setAssertiveMessage : setPoliteMessage;
    setMessage('');
    timerRef.current = setTimeout(() => {
      setMessage(next.message);
      // Space consecutive messages so the screen reader finishes one before the
      // next replaces the region's text (ANNOUNCE_SPACING_MS between drains).
      timerRef.current = setTimeout(drain, ANNOUNCE_SPACING_MS - ANNOUNCE_CLEAR_GAP_MS);
    }, ANNOUNCE_CLEAR_GAP_MS);
  }, []);

  const announce = useCallback(
    (message: string, politeness: Politeness = 'polite') => {
      queueRef.current.push({ message, politeness });
      if (timerRef.current === null) {
        timerRef.current = setTimeout(drain, 0);
      }
    },
    [drain],
  );

  // Register imperative handle so non-component code (store subscribers) can announce.
  useEffect(() => {
    _registerAnnounce(announce);
    return () => {
      // Only clear if WE are still the registered handle. A remount or a second
      // provider may have replaced it; blindly nulling would silence the live
      // one (announceImperative would no-op for the rest of the session).
      if (_announce === announce) _announce = null;
    };
  }, [announce]);

  // Drop any pending drain timer on unmount.
  useEffect(() => {
    return () => {
      if (timerRef.current !== null) {
        clearTimeout(timerRef.current);
        timerRef.current = null;
      }
    };
  }, []);

  return (
    <AriaLiveContext.Provider value={{ announce }}>
      {children}

      {/* Polite live region — read after current speech finishes */}
      <div
        role="status"
        aria-live="polite"
        aria-atomic="true"
        className="sr-only"
      >
        {politeMessage}
      </div>

      {/* Assertive live region — interrupts current speech */}
      <div
        role="alert"
        aria-live="assertive"
        aria-atomic="true"
        className="sr-only"
      >
        {assertiveMessage}
      </div>
    </AriaLiveContext.Provider>
  );
}

// ---------------------------------------------------------------------------
// Hook
// ---------------------------------------------------------------------------

/**
 * Returns an `announce` function that pushes a status message to the app-wide
 * aria-live region.
 *
 * ```ts
 * const announce = useAnnounce();
 * announce("Design analysis complete", "polite");
 * announce("Credential test failed", "assertive");
 * ```
 */
export function useAnnounce(): (message: string, politeness?: Politeness) => void {
  const ctx = useContext(AriaLiveContext);
  if (!ctx) {
    throw new Error('useAnnounce must be used within <AriaLiveProvider>');
  }
  return ctx.announce;
}

// ---------------------------------------------------------------------------
// Standalone imperative API (for non-component code like store subscribers)
// ---------------------------------------------------------------------------

let _announce: ((message: string, politeness?: Politeness) => void) | null = null;

/** Called once by the provider to register the imperative handle. */
export function _registerAnnounce(fn: (message: string, politeness?: Politeness) => void) {
  _announce = fn;
}

/**
 * Imperative announce — works outside React components (e.g. store
 * subscribers).  No-ops silently if the provider hasn't mounted yet.
 */
export function announceImperative(message: string, politeness: Politeness = 'polite') {
  _announce?.(message, politeness);
}
