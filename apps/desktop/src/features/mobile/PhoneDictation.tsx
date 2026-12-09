// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useLayoutEffect, useRef, useState } from "react";

interface SpeechResult extends Event {
  resultIndex: number;
  results: ArrayLike<{ isFinal: boolean; 0: { transcript: string } }>;
}

interface Recognition {
  processLocally: boolean;
  lang: string;
  addEventListener(type: "result", handler: (event: SpeechResult) => void): void;
  addEventListener(type: "error" | "end", handler: () => void): void;
  start(): void;
  stop(): void;
  abort(): void;
}

interface LocalSpeech {
  new (): Recognition;
  readonly prototype: Recognition;
}

export function PhoneDictation({ append }: { append: (words: string) => void }) {
  const speech = (window as Window & { SpeechRecognition?: LocalSpeech }).SpeechRecognition;
  const lang = navigator.language;
  const active = useRef<Recognition | null>(null);
  const [listening, setListening] = useState(false);
  const [error, setError] = useState(false);

  useLayoutEffect(
    () => () => {
      const engine = active.current;
      active.current = null;
      engine?.abort();
    },
    [],
  );

  if (!speech || !("processLocally" in speech.prototype)) return null;
  const toggle = () => {
    if (active.current) {
      active.current.stop();
      return;
    }
    setError(false);
    try {
      const engine = new speech();
      engine.processLocally = true;
      engine.lang = lang;
      engine.addEventListener("result", (event) => {
        if (active.current !== engine) return;
        for (let i = event.resultIndex; i < event.results.length; i++) {
          const result = event.results[i];
          if (result?.isFinal && result[0].transcript.trim()) append(result[0].transcript.trim());
        }
      });
      engine.addEventListener("end", () => {
        if (active.current !== engine) return;
        active.current = null;
        setListening(false);
      });
      engine.addEventListener("error", () => {
        if (active.current !== engine) return;
        active.current = null;
        setListening(false);
        setError(true);
      });
      active.current = engine;
      engine.start();
      setListening(true);
    } catch {
      active.current = null;
      setListening(false);
      setError(true);
    }
  };
  return (
    <>
      <button type="button" className="tm-btn" onClick={toggle} aria-pressed={listening}>
        {listening ? "Stop dictation" : "Dictate on device"}
      </button>
      {error && <output>On-device dictation is unavailable. You can still type your draft.</output>}
    </>
  );
}
