import { createContext, useContext, useEffect, useState, type ReactNode } from "react";
import { listen } from "@tauri-apps/api/event";
import { api } from "../lib/ipc";
import type { Locale } from "../lib/types";
import { en } from "./en";
import { zh } from "./zh";

const messages = { en, zh };
const LanguageContext = createContext(en);

export function LanguageProvider({ children }: { children: ReactNode }) {
  const [locale, setLocale] = useState<Locale | null>(null);

  useEffect(() => {
    let active = true;
    const apply = (value: Locale) => {
      if (!active) return;
      document.documentElement.lang = messages[value].locale;
      setLocale(value);
    };
    // Both webviews listen before reading the current preference. A save
    // that arrives during startup takes precedence over the initial read.
    let changed = false;
    const unlisten = listen<Locale>("language-changed", ({ payload }) => {
      changed = true;
      apply(payload);
    });
    unlisten.catch(console.error).then(() => api.getLanguage()).then((initial) => {
      if (!changed) apply(initial);
    }).catch(() => {
      if (!changed) apply(navigator.language.startsWith("zh") ? "zh" : "en");
    });
    return () => {
      active = false;
      unlisten.then((stop) => stop()).catch(console.error);
    };
  }, []);

  if (!locale) return null;
  return <LanguageContext.Provider value={messages[locale]}>{children}</LanguageContext.Provider>;
}

export function useMessages() {
  return useContext(LanguageContext);
}
