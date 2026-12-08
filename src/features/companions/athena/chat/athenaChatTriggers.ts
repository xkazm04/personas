/**
 * Turns started from somewhere other than the composer.
 *
 * Hold-to-talk in the app footer and app-initiated prompts (the Add-KPI
 * modal's "Ask Athena", for one) park a request in the store; this consumes it
 * through the normal `send()` pipeline so those turns get streaming, transcript
 * persistence and TTS exactly like a typed message.
 *
 * Each consumer claims its request ATOMICALLY against the live store rather
 * than from the render closure: StrictMode's dev double-invoke reuses the same
 * closure and `send()` flips `streaming` asynchronously, so reading the closure
 * value would fire the turn twice. Reading fresh and clearing makes the second
 * invoke see null and bail.
 */

import { useEffect, useRef } from 'react';
import { useAthenaStore } from '../athenaStore';
import { stripMarkdownForSpeech } from './athenaChatSpeech';

export function useAthenaChatTriggers(args: {
  streaming: boolean;
  send: (text: string, nonce?: string, systemSource?: string) => void;
  playProgressClip: (text: string) => void;
}): void {
  const { streaming, send, playProgressClip } = args;

  const voiceTurnRequest = useAthenaStore((s) => s.voiceTurnRequest);
  useEffect(() => {
    if (!voiceTurnRequest || streaming) return;
    const req = useAthenaStore.getState().voiceTurnRequest;
    if (!req) return;
    useAthenaStore.getState().setVoiceTurnRequest(null);
    send(req.text, undefined, req.source);
  }, [voiceTurnRequest, streaming, send]);

  const pendingChatPrompt = useAthenaStore((s) => s.pendingChatPrompt);
  useEffect(() => {
    if (!pendingChatPrompt || streaming) return;
    const req = useAthenaStore.getState().pendingChatPrompt;
    if (!req) return;
    useAthenaStore.getState().setPendingChatPrompt(null);
    // App-initiated prompts OPEN the panel — they begin a guided conversation,
    // so the frame shows the conversation, not Fusion's resting capsule.
    useAthenaStore.getState().openConversation();
    // `req.source` is the provenance label. Passing it is what stops an
    // app-composed prompt from impersonating the operator — see
    // `AppPromptRequest`. A request without one is genuinely his words.
    send(req.text, undefined, req.source);
  }, [pendingChatPrompt, streaming, send]);

  // Slice 6 — speak the hands-free decision aloud ONLY on Explain/Recommend.
  // The decision text is NOT auto-read when the bubble surfaces (it is on
  // screen to read); Athena speaks only when the user picks `0`, reading the
  // `recommendation`. Keyed on the decision id so it speaks exactly once.
  const decisionId = useAthenaStore((s) => s.pendingDecision?.id ?? null);
  const decisionExplained = useAthenaStore((s) => s.decisionExplained);
  const spokenForRef = useRef<string | null>(null);
  useEffect(() => {
    if (!decisionId) {
      spokenForRef.current = null;
      return;
    }
    if (!decisionExplained || spokenForRef.current === decisionId) return;
    spokenForRef.current = decisionId;
    const rec = useAthenaStore.getState().pendingDecision?.recommendation;
    // Markdown is stripped first so she never reads `**` / `-` aloud.
    if (rec) playProgressClip(stripMarkdownForSpeech(rec));
  }, [decisionId, decisionExplained, playProgressClip]);
}
