// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useEffect, useLayoutEffect, useRef, useState } from "react";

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
  available(options: { langs: string[]; processLocally: true }): Promise<string>;
}

export function PhoneDictation({ append }: { append: (words: string) => void }) {
  const speech = (window as Window & { SpeechRecognition?: LocalSpeech }).SpeechRecognition;
  const lang = navigator.language;
  const active = useRef<Recognition | null>(null);
  const [available, setAvailable] = useState(false);
  const [listening, setListening] = useState(false);
  const [error, setError] = useState(false);

  useEffect(() => {
    if (!speech?.available) return undefined;
    let current = true;
    void speech.available({ langs: [lang], processLocally: true }).then(
      (result) => {
        if (current) setAvailable(result === "available");
      },
      () => {
        if (current) setAvailable(false);
      },
    );
    return () => {
      current = false;
    };
  }, [speech, lang]);

  useLayoutEffect(
    () => () => {
      const engine = active.current;
      active.current = null;
      engine?.abort();
    },
    [],
  );

  if (!available || !speech) return null;
  const toggle = () => {
    if (active.current) {
      active.current.stop();
      return;
    }
    setError(false);
    try {
      const engine = new speech();
      if (!("processLocally" in engine)) return;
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
      {error && <output>Dictation unavailable. You can still type your draft.</output>}
    </>
  );
}
